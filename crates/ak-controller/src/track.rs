//! 记着哪些对象改过的有序表：状态里要复制的集合（Pod、ConfigMap……）都用它。
//!
//! `Tracked<K, V>` 读起来就是一个 `BTreeMap<K, V>`（`Deref`），但没有 `DerefMut`：所有改动都要走
//! 这里的方法（`insert`、`remove`、`get_mut`、`entry`、`values_mut`……），这些方法记下可能改了的键。
//! 高可用的主副本提交时只序列化记下的对象（见 `persist::FIELDS` 和 `ha::replicate`），不用每次把
//! 整个状态序列化一遍再比较。记下的是“可能改了”：`get_mut` 拿了没改也算，多记只会多比较一个对象，
//! 漏记才会出错，而漏记在编译时就被挡住了（拿不到 `&mut BTreeMap`）。
//!
//! - 新建的表（包括 `State::default()` 里的）记成“全部改过”：不知道它以前是什么样。
//! - `values_mut`、`iter_mut`、`clear` 这类一下碰到所有对象的方法也记成“全部改过”，提交时这个字段
//!   的对象都序列化出来和上次提交的比较（只限这一个字段）。
//! - 记的键太多（远多于表里的对象，比如没开高可用时没人来取）时也退成“全部改过”，内存不会一直涨。
//! - 表可以套表（`State::custom`：CRD → 它的自定义对象）：外层记下“这个 CRD 的对象可能改了”，里层记下
//!   “是哪几个对象”，提交时只序列化里层记下的那几个（`persist` 的 `take_custom`）。
//! - 改动记两份（[`Ch`]）：一份给高可用的主副本（`ha::gen_ops`），一份给 `--data-dir` 的增量日志
//!   （`plog.rs`），两边各取各的，互不影响。
use std::borrow::Borrow;
use std::collections::btree_map::{self, BTreeMap};
use std::collections::BTreeSet;
use std::ops::Deref;

/// 记下的改动
#[derive(Debug, Clone)]
pub struct Dirt<K> {
    /// 整个表都可能变了
    pub all: bool,
    /// 可能变了的对象（包括删掉的）；`all` 时不用
    pub keys: BTreeSet<K>,
    /// 有对象加进来或者删掉了（对象的顺序要重新写）
    pub members: bool,
}

impl<K> Dirt<K> {
    fn clean() -> Dirt<K> {
        Dirt {
            all: false,
            keys: BTreeSet::new(),
            members: false,
        }
    }
    fn everything() -> Dirt<K> {
        Dirt {
            all: true,
            keys: BTreeSet::new(),
            members: true,
        }
    }
    pub fn is_clean(&self) -> bool {
        !self.all && !self.members && self.keys.is_empty()
    }
}

/// 记下的改动给谁：两边各有一份，各自取走（`take_dirt_ch`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ch {
    /// 高可用的主副本（`ha::gen_ops`）
    Ha,
    /// `--data-dir` 的增量日志（`plog.rs`）
    Log,
}

/// 记的键超过这么多、而且比表里的对象多一倍时退成“全部改过”
const MAX_KEYS: usize = 4096;

pub struct Tracked<K: Ord + Clone, V> {
    map: BTreeMap<K, V>,
    dirt: Dirt<K>,
    /// 给增量日志的那一份（`Ch::Log`）
    log: Dirt<K>,
}

impl<K: Ord + Clone, V> Default for Tracked<K, V> {
    fn default() -> Self {
        Tracked {
            map: BTreeMap::new(),
            dirt: Dirt::everything(),
            log: Dirt::everything(),
        }
    }
}

impl<K: Ord + Clone + std::fmt::Debug, V: std::fmt::Debug> std::fmt::Debug for Tracked<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.map.fmt(f)
    }
}

impl<K: Ord + Clone, V: Clone> Clone for Tracked<K, V> {
    fn clone(&self) -> Self {
        // 拷贝出来的表不知道和谁比，记成全部改过
        Tracked {
            map: self.map.clone(),
            dirt: Dirt::everything(),
            log: Dirt::everything(),
        }
    }
}

impl<K: Ord + Clone, V> Deref for Tracked<K, V> {
    type Target = BTreeMap<K, V>;
    fn deref(&self) -> &BTreeMap<K, V> {
        &self.map
    }
}

impl<K: Ord + Clone, V> From<BTreeMap<K, V>> for Tracked<K, V> {
    fn from(map: BTreeMap<K, V>) -> Self {
        Tracked {
            map,
            dirt: Dirt::everything(),
            log: Dirt::everything(),
        }
    }
}

impl<K: Ord + Clone, V> FromIterator<(K, V)> for Tracked<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        BTreeMap::from_iter(iter).into()
    }
}

impl<'a, K: Ord + Clone, V> IntoIterator for &'a Tracked<K, V> {
    type Item = (&'a K, &'a V);
    type IntoIter = btree_map::Iter<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.map.iter()
    }
}

impl<'a, K: Ord + Clone, V> IntoIterator for &'a mut Tracked<K, V> {
    type Item = (&'a K, &'a mut V);
    type IntoIter = btree_map::IterMut<'a, K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<K: Ord + Clone, V> Tracked<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    fn mark(&mut self, k: K) {
        let n = self.map.len();
        for d in [&mut self.dirt, &mut self.log] {
            if d.all {
                continue;
            }
            d.keys.insert(k.clone());
            if d.keys.len() > MAX_KEYS && d.keys.len() > 2 * n {
                *d = Dirt::everything();
            }
        }
    }

    /// 有对象加进来或者删掉了
    fn members(&mut self) {
        self.dirt.members = true;
        self.log.members = true;
    }

    /// 记成全部改过
    pub fn mark_all(&mut self) {
        self.dirt = Dirt::everything();
        self.log = Dirt::everything();
    }

    /// 拿走记下的改动（高可用的那一份；之后从干净开始记）
    pub fn take_dirt(&mut self) -> Dirt<K> {
        std::mem::replace(&mut self.dirt, Dirt::clean())
    }

    /// 拿走记下的改动（`ch` 的那一份）
    pub fn take_dirt_ch(&mut self, ch: Ch) -> Dirt<K> {
        match ch {
            Ch::Ha => self.take_dirt(),
            Ch::Log => std::mem::replace(&mut self.log, Dirt::clean()),
        }
    }

    pub fn is_clean(&self) -> bool {
        self.dirt.is_clean()
    }

    pub fn insert(&mut self, k: K, v: V) -> Option<V> {
        self.mark(k.clone());
        let old = self.map.insert(k, v);
        if old.is_none() {
            self.members();
        }
        old
    }

    pub fn remove<Q>(&mut self, k: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.remove_entry(k).map(|(_, v)| v)
    }

    pub fn remove_entry<Q>(&mut self, k: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (k, v) = self.map.remove_entry(k)?;
        self.mark(k.clone());
        self.members();
        Some((k, v))
    }

    pub fn get_mut<Q>(&mut self, k: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let key = self.map.get_key_value(k)?.0.clone();
        self.mark(key);
        self.map.get_mut(k)
    }

    pub fn entry(&mut self, k: K) -> btree_map::Entry<'_, K, V> {
        if !self.map.contains_key(&k) {
            self.members();
        }
        self.mark(k.clone());
        self.map.entry(k)
    }

    pub fn values_mut(&mut self) -> btree_map::ValuesMut<'_, K, V> {
        self.mark_all();
        self.map.values_mut()
    }

    pub fn iter_mut(&mut self) -> btree_map::IterMut<'_, K, V> {
        self.mark_all();
        self.map.iter_mut()
    }

    /// 只留下 `keep` 为真的对象。判断时不能改对象（要改用 `retain_mut`，它记成全部改过）。
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let mut gone = Vec::new();
        self.map.retain(|k, v| {
            let k2 = keep(k, v);
            if !k2 {
                gone.push(k.clone());
            }
            k2
        });
        if !gone.is_empty() {
            self.members();
            for k in gone {
                self.mark(k);
            }
        }
    }

    pub fn retain_mut(&mut self, keep: impl FnMut(&K, &mut V) -> bool) {
        self.mark_all();
        self.map.retain(keep);
    }

    pub fn clear(&mut self) {
        self.mark_all();
        self.map.clear();
    }

    pub fn extend(&mut self, items: impl IntoIterator<Item = (K, V)>) {
        for (k, v) in items {
            self.insert(k, v);
        }
    }

    pub fn pop_first(&mut self) -> Option<(K, V)> {
        let (k, v) = self.map.pop_first()?;
        self.mark(k.clone());
        self.members();
        Some((k, v))
    }

    pub fn pop_last(&mut self) -> Option<(K, V)> {
        let (k, v) = self.map.pop_last()?;
        self.mark(k.clone());
        self.members();
        Some((k, v))
    }

    /// 拿一个对象来改，但**不记下**：只给取改动的代码用（`persist` 的 `custom` 字段取里面那一层表记下的改动），
    /// 别的地方改对象要用 [`Tracked::get_mut`]。
    pub fn get_mut_unrecorded<Q>(&mut self, k: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.map.get_mut(k)
    }

    /// 所有对象（可以改），**不记下**：同上，只给取改动的代码用
    pub fn values_mut_unrecorded(&mut self) -> btree_map::ValuesMut<'_, K, V> {
        self.map.values_mut()
    }

    /// 拿走整个表（留下一个空表，记成全部改过）
    pub fn take_all(&mut self) -> BTreeMap<K, V> {
        self.mark_all();
        std::mem::take(&mut self.map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_two_channels_are_taken_separately() {
        let mut t: Tracked<u64, String> = Tracked::new();
        assert!(t.take_dirt().all && t.take_dirt_ch(Ch::Log).all);
        t.insert(1, "a".into());
        let d = t.take_dirt_ch(Ch::Ha);
        assert_eq!(d.keys.len(), 1);
        t.get_mut(&1).unwrap().push('b');
        // 高可用的那一份只有后来的改动，日志的那一份两次的都有
        assert!(!t.take_dirt().members);
        let d = t.take_dirt_ch(Ch::Log);
        assert!(d.members && d.keys.contains(&1));
        assert!(t.take_dirt_ch(Ch::Log).is_clean());
        t.mark_all();
        assert!(t.take_dirt_ch(Ch::Log).all && t.take_dirt().all);
    }

    #[test]
    fn records_what_may_have_changed() {
        let mut t: Tracked<u64, String> = Tracked::new();
        assert!(t.take_dirt().all, "a new table is all dirty");
        assert!(t.take_dirt().is_clean());
        t.insert(1, "a".into());
        t.insert(2, "b".into());
        let d = t.take_dirt();
        assert!(!d.all && d.members);
        assert_eq!(d.keys.into_iter().collect::<Vec<_>>(), vec![1, 2]);
        // 改已有的对象：不动顺序
        t.get_mut(&1).unwrap().push('x');
        t.insert(2, "c".into());
        assert!(t.get_mut(&9).is_none());
        let d = t.take_dirt();
        assert!(!d.members);
        assert_eq!(d.keys.into_iter().collect::<Vec<_>>(), vec![1, 2]);
        t.retain(|k, _| *k != 1);
        let d = t.take_dirt();
        assert!(d.members && d.keys.contains(&1) && d.keys.len() == 1);
        t.values_mut().for_each(|v| v.push('!'));
        assert!(t.take_dirt().all);
        t.entry(5).or_default();
        let d = t.take_dirt();
        assert!(d.members && d.keys.contains(&5));
        // 记得太多就退成全部改过
        for i in 0..(MAX_KEYS as u64 + 10) {
            t.insert(i + 100, String::new());
            t.remove(&(i + 100));
        }
        assert!(t.take_dirt().all);
    }
}
