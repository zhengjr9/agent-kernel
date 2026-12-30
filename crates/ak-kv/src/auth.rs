//! 认证和 RBAC，和 etcd 的 auth 一样的语义（etcdctl 的 `user` / `role` / `auth` 命令都能用）：
//! - 用户有密码（PBKDF2-HMAC-SHA256 加随机盐；etcd 用 bcrypt，所以 etcd 的快照里的密码 akv 认不了）
//!   或者没有密码（只能靠客户端证书的 CN 认人），有一组角色；
//! - 角色有一组权限：READ / WRITE / READWRITE 一个键或者一个范围（`range_end` 是 `\0` 时到最后）；
//!   `root` 角色什么都能做，管理操作（用户、角色、成员、维护）只有 `root` 角色能做；
//! - `auth enable` 要先有 `root` 用户、并且它有 `root` 角色；开了以后每个请求要带
//!   `Authenticate` 发的令牌（gRPC 的 `token` 元数据、JSON 网关的 `Authorization` 头），或者用
//!   客户端证书（CN 就是用户名）；
//! - 改动都走 Raft 日志（在 `Mvcc` 里应用），每个改动把认证的修订号加一；令牌（etcd 的 simple
//!   token：随机串加 `.` 加编号）也经日志发给所有副本，令牌发出以后认证的数据又改过的，请求报
//!   “revision of auth store is old”（客户端重新认证），5 分钟不用就过期。
use crate::codec::{Res, R, W};
use std::collections::{BTreeMap, BTreeSet};

pub const ROOT: &str = "root";

/// 权限类型（authpb.Permission.Type）
pub const READ: u8 = 0;
pub const WRITE: u8 = 1;
pub const READWRITE: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Perm {
    pub typ: u8,
    pub key: Vec<u8>,
    pub range_end: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct User {
    /// 盐（16 字节）加 PBKDF2 的结果（32 字节）；空是没有密码
    pub hash: Vec<u8>,
    pub roles: BTreeSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AuthStore {
    pub enabled: bool,
    /// 认证数据的修订号（新集群是 1，和 etcd 一样）
    pub revision: u64,
    pub users: BTreeMap<String, User>,
    pub roles: BTreeMap<String, Vec<Perm>>,
}

/// 日志里的认证操作
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOp {
    Enable,
    Disable,
    UserAdd {
        name: String,
        hash: Vec<u8>,
        no_password: bool,
    },
    UserDelete(String),
    UserChangePassword {
        name: String,
        hash: Vec<u8>,
    },
    UserGrantRole {
        user: String,
        role: String,
    },
    UserRevokeRole {
        user: String,
        role: String,
    },
    RoleAdd(String),
    RoleDelete(String),
    RoleGrantPermission {
        role: String,
        perm: Perm,
    },
    RoleRevokePermission {
        role: String,
        key: Vec<u8>,
        range_end: Vec<u8>,
    },
    /// 发令牌（所有副本都记下这个令牌）
    Authenticate {
        name: String,
        token: String,
    },
}

/// etcd 的 rpctypes 里认证相关的错误文字
pub mod err {
    pub const USER_EMPTY: &str = "etcdserver: user name is empty";
    pub const USER_EXISTS: &str = "etcdserver: user name already exists";
    pub const USER_NOT_FOUND: &str = "etcdserver: user name not found";
    pub const ROLE_EXISTS: &str = "etcdserver: role name already exists";
    pub const ROLE_NOT_FOUND: &str = "etcdserver: role name not found";
    pub const ROLE_EMPTY: &str = "etcdserver: role name is empty";
    pub const AUTH_FAILED: &str = "etcdserver: authentication failed, invalid user ID or password";
    pub const PERMISSION_DENIED: &str = "etcdserver: permission denied";
    pub const ROLE_NOT_GRANTED: &str = "etcdserver: role is not granted to the user";
    pub const PERMISSION_NOT_GRANTED: &str = "etcdserver: permission is not granted to the role";
    pub const NOT_ENABLED: &str = "etcdserver: authentication is not enabled";
    pub const INVALID_TOKEN: &str = "etcdserver: invalid auth token";
    pub const INVALID_MGMT: &str = "etcdserver: invalid auth management";
    pub const OLD_REVISION: &str = "etcdserver: revision of auth store is old";
    pub const ROOT_USER_MISSING: &str = "etcdserver: root user does not exist";
    pub const ROOT_ROLE_MISSING: &str = "etcdserver: root user does not have root role";
    pub const NO_PASSWORD: &str = "etcdserver: password is empty";
}

impl AuthStore {
    pub fn new() -> AuthStore {
        AuthStore {
            revision: 1,
            ..Default::default()
        }
    }

    pub fn is_admin(&self, user: &str) -> bool {
        self.users.get(user).is_some_and(|u| u.roles.contains(ROOT))
    }

    /// 应用一条认证操作（确定性的：所有副本得到同样的结果）。
    pub fn apply(&mut self, op: &AuthOp) -> Result<(), String> {
        use err::*;
        match op {
            AuthOp::Enable => {
                if self.enabled {
                    return Ok(());
                }
                let root = self.users.get(ROOT).ok_or(ROOT_USER_MISSING)?;
                if !root.roles.contains(ROOT) {
                    return Err(ROOT_ROLE_MISSING.into());
                }
                self.enabled = true;
                // etcd 打开认证时不改修订号（关掉时改）
                return Ok(());
            }
            AuthOp::Disable => {
                if !self.enabled {
                    return Ok(());
                }
                self.enabled = false;
            }
            AuthOp::UserAdd {
                name,
                hash,
                no_password,
            } => {
                if name.is_empty() {
                    return Err(USER_EMPTY.into());
                }
                if self.users.contains_key(name) {
                    return Err(USER_EXISTS.into());
                }
                let _ = no_password;
                self.users.insert(
                    name.clone(),
                    User {
                        hash: hash.clone(),
                        roles: BTreeSet::new(),
                    },
                );
            }
            AuthOp::UserDelete(name) => {
                if self.enabled && name == ROOT {
                    return Err(INVALID_MGMT.into());
                }
                if self.users.remove(name).is_none() {
                    return Err(USER_NOT_FOUND.into());
                }
            }
            AuthOp::UserChangePassword { name, hash } => {
                let u = self.users.get_mut(name).ok_or(USER_NOT_FOUND)?;
                u.hash = hash.clone();
            }
            AuthOp::UserGrantRole { user, role } => {
                if !self.users.contains_key(user) {
                    return Err(USER_NOT_FOUND.into());
                }
                if role != ROOT && !self.roles.contains_key(role) {
                    return Err(ROLE_NOT_FOUND.into());
                }
                let u = self.users.get_mut(user).unwrap();
                if !u.roles.insert(role.clone()) {
                    return Ok(()); // 已经有了：etcd 也不报错、不改修订号
                }
            }
            AuthOp::UserRevokeRole { user, role } => {
                if self.enabled && user == ROOT && role == ROOT {
                    return Err(INVALID_MGMT.into());
                }
                let u = self.users.get_mut(user).ok_or(USER_NOT_FOUND)?;
                if !u.roles.remove(role) {
                    return Err(ROLE_NOT_GRANTED.into());
                }
            }
            AuthOp::RoleAdd(name) => {
                if name.is_empty() {
                    return Err(ROLE_EMPTY.into());
                }
                if self.roles.contains_key(name) {
                    return Err(ROLE_EXISTS.into());
                }
                self.roles.insert(name.clone(), Vec::new());
            }
            AuthOp::RoleDelete(name) => {
                if self.enabled && name == ROOT {
                    return Err(INVALID_MGMT.into());
                }
                if self.roles.remove(name).is_none() {
                    return Err(ROLE_NOT_FOUND.into());
                }
                for u in self.users.values_mut() {
                    u.roles.remove(name);
                }
            }
            AuthOp::RoleGrantPermission { role, perm } => {
                let r = self.roles.get_mut(role).ok_or(ROLE_NOT_FOUND)?;
                match r
                    .iter_mut()
                    .find(|p| p.key == perm.key && p.range_end == perm.range_end)
                {
                    Some(p) => p.typ = perm.typ,
                    None => {
                        r.push(perm.clone());
                        // etcd 按键排（键一样时后来的在后面）
                        r.sort_by(|a, b| a.key.cmp(&b.key));
                    }
                }
            }
            AuthOp::RoleRevokePermission {
                role,
                key,
                range_end,
            } => {
                let r = self.roles.get_mut(role).ok_or(ROLE_NOT_FOUND)?;
                let before = r.len();
                r.retain(|p| !(&p.key == key && &p.range_end == range_end));
                if r.len() == before {
                    return Err(PERMISSION_NOT_GRANTED.into());
                }
            }
            AuthOp::Authenticate { name, .. } => {
                if !self.enabled {
                    return Err(NOT_ENABLED.into());
                }
                if !self.users.contains_key(name) {
                    return Err(AUTH_FAILED.into());
                }
                return Ok(()); // 不改修订号
            }
        }
        self.revision += 1;
        Ok(())
    }

    /// 用户名和密码对不对（在收到请求的副本上算，不进日志）
    pub fn check_password(&self, name: &str, password: &str) -> Result<(), String> {
        let u = self.users.get(name).ok_or(err::AUTH_FAILED)?;
        if u.hash.len() != 48 || !verify_password(&u.hash, password) {
            return Err(err::AUTH_FAILED.into());
        }
        Ok(())
    }

    /// 用户 `user` 能不能对 [key, range_end) 做 `typ`（READ 或 WRITE）。`range_end` 空是一个键，
    /// `\0` 是从 key 到最后。和 etcd 一样：所有角色的权限合起来要盖住整个范围。
    pub fn permitted(&self, user: &str, typ: u8, key: &[u8], range_end: &[u8]) -> bool {
        let Some(u) = self.users.get(user) else {
            return false;
        };
        if u.roles.contains(ROOT) {
            return true;
        }
        // 每个权限是一个区间 [lo, hi)，hi 是 None 时到无穷
        let mut ivs: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        for r in &u.roles {
            for p in self.roles.get(r).into_iter().flatten() {
                if p.typ != READWRITE && p.typ != typ {
                    continue;
                }
                ivs.push(interval(&p.key, &p.range_end));
            }
        }
        if range_end.is_empty() {
            // 一个键：落在某个区间里就行
            return ivs.iter().any(|(lo, hi)| {
                key >= lo.as_slice() && hi.as_ref().is_none_or(|h| key < h.as_slice())
            });
        }
        let (lo, hi) = interval(key, range_end);
        covers(&mut ivs, &lo, hi.as_deref())
    }

    // ------------------------------------------------------------------ 快照

    pub fn encode(&self, w: &mut W) {
        w.bool(self.enabled).u(self.revision);
        w.u(self.users.len() as u64);
        for (n, u) in &self.users {
            w.bytes(n.as_bytes()).bytes(&u.hash).u(u.roles.len() as u64);
            for r in &u.roles {
                w.bytes(r.as_bytes());
            }
        }
        w.u(self.roles.len() as u64);
        for (n, ps) in &self.roles {
            w.bytes(n.as_bytes()).u(ps.len() as u64);
            for p in ps {
                w.u(p.typ as u64).bytes(&p.key).bytes(&p.range_end);
            }
        }
    }

    pub fn decode(r: &mut R) -> Res<AuthStore> {
        let s = |r: &mut R| -> Res<String> { Ok(String::from_utf8_lossy(r.bytes()?).into_owned()) };
        let mut a = AuthStore {
            enabled: r.bool()?,
            revision: r.u()?,
            ..Default::default()
        };
        for _ in 0..r.u()? {
            let n = s(r)?;
            let hash = r.vec()?;
            let mut roles = BTreeSet::new();
            for _ in 0..r.u()? {
                roles.insert(s(r)?);
            }
            a.users.insert(n, User { hash, roles });
        }
        for _ in 0..r.u()? {
            let n = s(r)?;
            let mut ps = Vec::new();
            for _ in 0..r.u()? {
                ps.push(Perm {
                    typ: r.u()? as u8,
                    key: r.vec()?,
                    range_end: r.vec()?,
                });
            }
            a.roles.insert(n, ps);
        }
        Ok(a)
    }
}

/// etcd 的区间：range_end 空是一个点 [key, key+\0)，`\0` 是到无穷
fn interval(key: &[u8], range_end: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    if range_end.is_empty() {
        let mut hi = key.to_vec();
        hi.push(0);
        (key.to_vec(), Some(hi))
    } else if range_end == [0] {
        (key.to_vec(), None)
    } else {
        (key.to_vec(), Some(range_end.to_vec()))
    }
}

/// 区间的并集盖不盖得住 [lo, hi)
fn covers(ivs: &mut [(Vec<u8>, Option<Vec<u8>>)], lo: &[u8], hi: Option<&[u8]>) -> bool {
    ivs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut at = lo.to_vec();
    for (a, b) in ivs.iter() {
        if a.as_slice() > at.as_slice() {
            break; // 有空隙
        }
        match b {
            None => return true,
            Some(b) if b.as_slice() > at.as_slice() => at = b.clone(),
            _ => {}
        }
        if hi.is_some_and(|h| at.as_slice() >= h) {
            return true;
        }
    }
    hi.is_some_and(|h| at.as_slice() >= h)
}

// ------------------------------------------------------------------ 编码（日志条目）

impl AuthOp {
    pub fn encode(&self, w: &mut W) {
        let s = |w: &mut W, x: &str| {
            w.bytes(x.as_bytes());
        };
        match self {
            AuthOp::Enable => {
                w.u(0);
            }
            AuthOp::Disable => {
                w.u(1);
            }
            AuthOp::UserAdd {
                name,
                hash,
                no_password,
            } => {
                w.u(2);
                s(w, name);
                w.bytes(hash).bool(*no_password);
            }
            AuthOp::UserDelete(n) => {
                w.u(3);
                s(w, n);
            }
            AuthOp::UserChangePassword { name, hash } => {
                w.u(4);
                s(w, name);
                w.bytes(hash);
            }
            AuthOp::UserGrantRole { user, role } => {
                w.u(5);
                s(w, user);
                s(w, role);
            }
            AuthOp::UserRevokeRole { user, role } => {
                w.u(6);
                s(w, user);
                s(w, role);
            }
            AuthOp::RoleAdd(n) => {
                w.u(7);
                s(w, n);
            }
            AuthOp::RoleDelete(n) => {
                w.u(8);
                s(w, n);
            }
            AuthOp::RoleGrantPermission { role, perm } => {
                w.u(9);
                s(w, role);
                w.u(perm.typ as u64).bytes(&perm.key).bytes(&perm.range_end);
            }
            AuthOp::RoleRevokePermission {
                role,
                key,
                range_end,
            } => {
                w.u(10);
                s(w, role);
                w.bytes(key).bytes(range_end);
            }
            AuthOp::Authenticate { name, token } => {
                w.u(11);
                s(w, name);
                s(w, token);
            }
        }
    }

    pub fn decode(r: &mut R) -> Res<AuthOp> {
        let s = |r: &mut R| -> Res<String> { Ok(String::from_utf8_lossy(r.bytes()?).into_owned()) };
        Ok(match r.u()? {
            0 => AuthOp::Enable,
            1 => AuthOp::Disable,
            2 => AuthOp::UserAdd {
                name: s(r)?,
                hash: r.vec()?,
                no_password: r.bool()?,
            },
            3 => AuthOp::UserDelete(s(r)?),
            4 => AuthOp::UserChangePassword {
                name: s(r)?,
                hash: r.vec()?,
            },
            5 => AuthOp::UserGrantRole {
                user: s(r)?,
                role: s(r)?,
            },
            6 => AuthOp::UserRevokeRole {
                user: s(r)?,
                role: s(r)?,
            },
            7 => AuthOp::RoleAdd(s(r)?),
            8 => AuthOp::RoleDelete(s(r)?),
            9 => AuthOp::RoleGrantPermission {
                role: s(r)?,
                perm: Perm {
                    typ: r.u()? as u8,
                    key: r.vec()?,
                    range_end: r.vec()?,
                },
            },
            10 => AuthOp::RoleRevokePermission {
                role: s(r)?,
                key: r.vec()?,
                range_end: r.vec()?,
            },
            11 => AuthOp::Authenticate {
                name: s(r)?,
                token: s(r)?,
            },
            x => return Err(format!("unknown auth op {x}")),
        })
    }
}

// ------------------------------------------------------------------ 密码和令牌

const PBKDF2_ROUNDS: u32 = 20_000;

/// 密码的哈希：16 字节随机盐加 PBKDF2-HMAC-SHA256（20000 轮）
pub fn hash_password(password: &str) -> Vec<u8> {
    use ring::rand::SecureRandom;
    let mut salt = [0u8; 16];
    let _ = ring::rand::SystemRandom::new().fill(&mut salt);
    let mut out = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZeroU32::new(PBKDF2_ROUNDS).unwrap(),
        &salt,
        password.as_bytes(),
        &mut out,
    );
    let mut h = salt.to_vec();
    h.extend_from_slice(&out);
    h
}

fn verify_password(hash: &[u8], password: &str) -> bool {
    ring::pbkdf2::verify(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        std::num::NonZeroU32::new(PBKDF2_ROUNDS).unwrap(),
        &hash[..16],
        password.as_bytes(),
        &hash[16..],
    )
    .is_ok()
}

/// etcd 的 simple token：16 个随机字母、`.`、编号
pub fn new_token(index: u64) -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    let s: String = b
        .iter()
        .map(|x| {
            let c = x % 52;
            (if c < 26 { b'a' + c } else { b'A' + c - 26 }) as char
        })
        .collect();
    format!("{s}.{index}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> AuthStore {
        let mut a = AuthStore::new();
        for op in [
            AuthOp::RoleAdd("r".into()),
            AuthOp::UserAdd {
                name: "alice".into(),
                hash: hash_password("pw"),
                no_password: false,
            },
            AuthOp::UserGrantRole {
                user: "alice".into(),
                role: "r".into(),
            },
            AuthOp::RoleGrantPermission {
                role: "r".into(),
                perm: Perm {
                    typ: READ,
                    key: b"a/".to_vec(),
                    range_end: b"a0".to_vec(),
                },
            },
            AuthOp::RoleGrantPermission {
                role: "r".into(),
                perm: Perm {
                    typ: READWRITE,
                    key: b"a0".to_vec(),
                    range_end: b"b".to_vec(),
                },
            },
            AuthOp::RoleGrantPermission {
                role: "r".into(),
                perm: Perm {
                    typ: WRITE,
                    key: b"k".to_vec(),
                    range_end: Vec::new(),
                },
            },
        ] {
            a.apply(&op).unwrap();
        }
        a
    }

    #[test]
    fn permissions_cover_ranges() {
        let a = store();
        assert_eq!(a.revision, 7);
        assert!(a.permitted("alice", READ, b"a/x", b""));
        assert!(!a.permitted("alice", WRITE, b"a/x", b""));
        // 两个相接的区间合起来盖住 [a/, b)
        assert!(a.permitted("alice", READ, b"a/", b"b"));
        assert!(!a.permitted("alice", READ, b"a/", b"c"));
        assert!(!a.permitted("alice", READ, b"a/", b"\0"));
        assert!(a.permitted("alice", WRITE, b"k", b""));
        assert!(!a.permitted("alice", WRITE, b"k2", b""));
        assert!(!a.permitted("bob", READ, b"a/x", b""));
        a.check_password("alice", "pw").unwrap();
        assert_eq!(
            a.check_password("alice", "no").unwrap_err(),
            err::AUTH_FAILED
        );
        // 快照来回
        let mut w = W::new();
        a.encode(&mut w);
        let b = AuthStore::decode(&mut R::new(&w.b)).unwrap();
        assert_eq!(b.users, a.users);
        assert_eq!(b.roles, a.roles);
        assert_eq!(b.revision, 7);
    }

    #[test]
    fn root_rules() {
        let mut a = store();
        assert_eq!(
            a.apply(&AuthOp::Enable).unwrap_err(),
            err::ROOT_USER_MISSING
        );
        a.apply(&AuthOp::UserAdd {
            name: ROOT.into(),
            hash: hash_password("x"),
            no_password: false,
        })
        .unwrap();
        assert_eq!(
            a.apply(&AuthOp::Enable).unwrap_err(),
            err::ROOT_ROLE_MISSING
        );
        a.apply(&AuthOp::UserGrantRole {
            user: ROOT.into(),
            role: ROOT.into(),
        })
        .unwrap();
        a.apply(&AuthOp::Enable).unwrap();
        assert!(a.permitted(ROOT, WRITE, b"\0", b"\0"));
        assert_eq!(
            a.apply(&AuthOp::UserDelete(ROOT.into())).unwrap_err(),
            err::INVALID_MGMT
        );
        assert_eq!(
            a.apply(&AuthOp::UserRevokeRole {
                user: "alice".into(),
                role: "nope".into()
            })
            .unwrap_err(),
            err::ROLE_NOT_GRANTED
        );
        let mut w = W::new();
        AuthOp::RoleGrantPermission {
            role: "r".into(),
            perm: Perm {
                typ: 2,
                key: b"x".to_vec(),
                range_end: vec![0],
            },
        }
        .encode(&mut w);
        assert!(matches!(
            AuthOp::decode(&mut R::new(&w.b)).unwrap(),
            AuthOp::RoleGrantPermission { .. }
        ));
    }
}
