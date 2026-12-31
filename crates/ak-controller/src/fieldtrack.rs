//! 字段级的改动记录：状态结构体里序列化起来贵的字段（Pod 的 `meta`、`spec`、`output`……）包一层 [`Tr`]。
//!
//! `Tr<T>` 读起来就是 `T`（`Deref`），拿 `&mut`（`DerefMut`）时记下“这个字段可能改了”。高可用的主副本、
//! `--data-dir` 的增量日志提交一个改过的对象时（`track.rs` 记着“哪个对象可能改了”），只把记下的字段重新
//! 序列化，没记下的字段用上次提交出去的那一段原文（`ha.rs` 的 `Tip`），所以改了 Pod 的 phase 只序列化
//! phase 这几个便宜的标量字段，不碰 spec 里的程序和 env、meta 里的标签、几十 KiB 的输出。
//!
//! 和 `track.rs` 一样，记下的是“可能改了”（拿了 `&mut` 没改也算），多记只多序列化一个字段，漏记才会错，
//! 而漏记在编译时就被挡住了（没有 `&mut T` 就改不了）。新建的、拷贝出来的都记成改过（不知道和谁比）。
//! 提交以后由取走记录的一方清掉（[`Tr::take_dirty`]）。`==`、`Debug` 只看里面的值。
use std::ops::{Deref, DerefMut};

pub struct Tr<T> {
    v: T,
    dirty: bool,
}

impl<T> Tr<T> {
    pub fn new(v: T) -> Tr<T> {
        Tr { v, dirty: true }
    }
    /// 上次取走以后可能改过（取走以后清掉）
    pub fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }
    /// 不记录地改（只用于不影响序列化结果的地方）
    pub fn get_mut_unrecorded(&mut self) -> &mut T {
        &mut self.v
    }
    pub fn into_inner(self) -> T {
        self.v
    }
    /// 换成新的值
    pub fn set(&mut self, v: T) {
        self.v = v;
        self.dirty = true;
    }
}

impl<T> Deref for Tr<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.v
    }
}

impl<T> DerefMut for Tr<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.dirty = true;
        &mut self.v
    }
}

impl<T> From<T> for Tr<T> {
    fn from(v: T) -> Tr<T> {
        Tr::new(v)
    }
}

impl From<&str> for Tr<String> {
    fn from(v: &str) -> Tr<String> {
        Tr::new(v.to_string())
    }
}

impl<T: Clone> Clone for Tr<T> {
    fn clone(&self) -> Tr<T> {
        Tr::new(self.v.clone())
    }
}

impl<T: Default> Default for Tr<T> {
    fn default() -> Tr<T> {
        Tr::new(T::default())
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Tr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.v.fmt(f)
    }
}

impl<T: PartialEq> PartialEq for Tr<T> {
    fn eq(&self, o: &Tr<T>) -> bool {
        self.v == o.v
    }
}

impl<T: PartialEq> PartialEq<T> for Tr<T> {
    fn eq(&self, o: &T) -> bool {
        self.v == *o
    }
}

impl<T: std::fmt::Display> std::fmt::Display for Tr<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.v.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_mutable_access() {
        let mut t = Tr::new(String::from("a"));
        assert!(t.take_dirty(), "new values count as changed");
        assert!(!t.take_dirty());
        assert_eq!(t.len(), 1);
        assert!(!t.is_dirty(), "reading does not record");
        t.push('b');
        assert!(t.take_dirty());
        *t = "c".into();
        assert!(t.take_dirty());
        assert_eq!(t, String::from("c"));
        let c = t.clone();
        assert!(
            c.is_dirty(),
            "a copy does not know what it is compared with"
        );
        t.get_mut_unrecorded().push('d');
        assert!(!t.is_dirty());
    }
}
