//! K-buckets contain only peers that proved their pinned endpoint reachable.
use super::{Point, Record, MAX_HINTS};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};

pub(super) type Key = [u8; 32];
pub(super) const K: usize = MAX_HINTS;
pub(super) const ALPHA: usize = 3;

pub(in crate::internet::community) fn rendezvous_target(inbox: &Key, encryption_key: &Key) -> Key {
    Sha256::new()
        .chain_update(b"eclipse-private-rendezvous-target-v1\0")
        .chain_update(inbox)
        .chain_update(encryption_key)
        .finalize()
        .into()
}

pub(super) fn node_key(point: &Point) -> Key {
    // All wire and cache entry points validate the key before using it.
    let bytes = super::unhex::<32>(point.id()).expect("validated community node key");
    Sha256::digest(bytes).into()
}

pub(super) fn distance(a: &Key, b: &Key) -> Key {
    std::array::from_fn(|i| a[i] ^ b[i])
}

fn bucket(local: &Key, peer: &Key) -> Option<u8> {
    distance(local, peer)
        .iter()
        .enumerate()
        .find_map(|(i, &d)| (d != 0).then(|| (i * 8 + d.leading_zeros() as usize) as u8))
}

struct Entry {
    key: Key,
    record: Record,
    checked: u64,
    misses: u8,
}

#[derive(Default)]
struct Bucket {
    live: VecDeque<Entry>,
    // A newer responsive peer waits for a vacancy. Seeing a newcomer alone
    // does not evict an established peer or advertise a pending candidate.
    replacement: Option<Record>,
    refreshed: u64,
}

impl Bucket {
    fn expire(&mut self, now: u64) {
        self.live.retain(|e| e.record.expires > now);
        if self.replacement.as_ref().is_some_and(|r| r.expires <= now) {
            self.replacement = None;
        }
        if self.live.len() < K {
            if let Some(record) = self.replacement.take() {
                self.live.push_back(Entry {
                    key: node_key(&record.point),
                    record,
                    checked: 0,
                    misses: 0,
                });
            }
        }
    }
}

pub(super) struct Table {
    local: Key,
    buckets: BTreeMap<u8, Bucket>,
    clock: u64,
    refreshes: u64,
}

impl Table {
    pub fn new(local: Key) -> Self {
        Self {
            local,
            buckets: BTreeMap::new(),
            clock: 0,
            refreshes: 0,
        }
    }

    pub fn expire(&mut self, now: u64) {
        self.buckets.retain(|_, bucket| {
            bucket.expire(now);
            !bucket.live.is_empty()
        });
    }

    pub fn confirmed(&mut self, record: Record) {
        let key = node_key(&record.point);
        let Some(index) = bucket(&self.local, &key) else {
            return;
        };
        let peers = self.buckets.entry(index).or_default();
        self.clock += 1;
        if let Some(i) = peers
            .live
            .iter()
            .position(|e| e.record.point.id() == record.point.id())
        {
            if peers.live[i].record.point != record.point
                && record.expires < peers.live[i].record.expires
            {
                return;
            }
            peers.live.remove(i);
        } else if peers.live.len() == K {
            peers.replacement = Some(record);
            return;
        }
        peers.live.push_back(Entry {
            key,
            record,
            checked: self.clock,
            misses: 0,
        });
    }

    pub fn missed(&mut self, point: &Point, now: u64) {
        let Some(index) = bucket(&self.local, &node_key(point)) else {
            return;
        };
        if let Some(peers) = self.buckets.get_mut(&index) {
            if let Some(i) = peers.live.iter().position(|e| e.record.point == *point) {
                peers.live[i].misses += 1;
                if peers.live[i].misses >= 2 {
                    peers.live.remove(i);
                }
            }
            peers.expire(now);
        }
    }

    pub fn contains(&self, point: &Point) -> bool {
        bucket(&self.local, &node_key(point))
            .and_then(|index| self.buckets.get(&index))
            .is_some_and(|bucket| bucket.live.iter().any(|e| e.record.point == *point))
    }

    pub fn nearest(&self, target: &Key, accept: impl Fn(&Point) -> bool) -> Vec<Record> {
        let mut rows: Vec<_> = self
            .buckets
            .values()
            .flat_map(|b| &b.live)
            .filter(|e| accept(&e.record.point))
            .map(|e| (distance(target, &e.key), &e.record))
            .collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        rows.into_iter().take(K).map(|(_, r)| r.clone()).collect()
    }

    pub fn oldest(&mut self, count: usize) -> Vec<Point> {
        let mut entries: Vec<_> = self
            .buckets
            .values_mut()
            .flat_map(|b| &mut b.live)
            .collect();
        entries.sort_unstable_by_key(|e| e.checked);
        entries
            .into_iter()
            .take(count)
            .map(|entry| {
                self.clock += 1;
                entry.checked = self.clock;
                entry.record.point.clone()
            })
            .collect()
    }

    pub fn refresh_target(&mut self) -> Key {
        // Also seek our own neighborhood: small or newly joined tables may
        // not yet contain any peers in their closest distance buckets.
        self.refreshes += 1;
        if self.refreshes % 4 == 0 {
            return self.local;
        }
        let Some((&index, bucket)) = self.buckets.iter_mut().min_by_key(|(_, b)| b.refreshed)
        else {
            return self.local;
        };
        self.clock += 1;
        bucket.refreshed = self.clock;
        let mut target = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut target);
        let byte = usize::from(index / 8);
        let bit = 0x80 >> (index % 8);
        let higher = !(bit | (bit - 1));
        target[..byte].copy_from_slice(&self.local[..byte]);
        target[byte] =
            (target[byte] & (bit - 1)) | (self.local[byte] & higher) | ((!self.local[byte]) & bit);
        target
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(n: u32) -> Record {
        let mut key = [11u8; 32];
        key[..4].copy_from_slice(&n.to_be_bytes());
        Record {
            point: Point {
                key: hex::encode(key),
                address: ([127, 0, 0, 1], 1000 + (n % 30000) as u16).into(),
                certificate: hex::encode([9; 32]),
            },
            expires: 110,
            signature: String::new(),
        }
    }
    #[test]
    fn bucket_bounds_favor_responsive_peers_and_promote_only_live_replacements() {
        let local = [0; 32];
        assert_eq!(bucket(&local, &local), None);
        let mut low = [0; 32];
        low[31] = 1;
        assert_eq!(bucket(&local, &low), Some(255));
        let mut table = Table::new(local);
        let rows = (0..1000)
            .map(record)
            .filter(|r| bucket(&local, &node_key(&r.point)) == Some(0))
            .take(K + 1)
            .collect::<Vec<_>>();
        for r in &rows {
            table.confirmed(r.clone());
        }
        let old = &rows[0].point;
        let extra = &rows[K].point;
        assert!(table.contains(old));
        assert!(!table.contains(extra));
        assert_eq!(table.nearest(&local, |_| true).len(), K);
        table.missed(old, 100);
        assert!(table.contains(old));
        table.confirmed(rows[0].clone());
        table.missed(old, 101);
        assert!(table.contains(old));
        table.missed(old, 102);
        assert!(!table.contains(old));
        assert!(table.contains(extra));
        let result = table.nearest(&node_key(extra), |_| true);
        assert_eq!(&result[0].point, extra);
        assert!(result
            .windows(2)
            .all(|r| distance(&node_key(extra), &node_key(&r[0].point))
                < distance(&node_key(extra), &node_key(&r[1].point))));
        assert_eq!(bucket(&local, &table.refresh_target()), Some(0));
        table.expire(110);
        assert!(table.nearest(&local, |_| true).is_empty());
    }

    #[test]
    fn learned_addresses_stay_in_an_authorized_scope_and_targets_are_opaque() {
        let origin = "8.8.4.4:3478".parse().unwrap();
        for addr in [
            "0.1.1.1:1",
            "10.1.2.3:1",
            "127.0.0.1:1",
            "169.254.1.2:1",
            "100.64.1.2:1",
            "198.18.0.1:1",
            "203.0.113.1:1",
            "240.0.0.1:1",
            "[ff02::1]:1",
            "[::ffff:127.0.0.1]:1",
            "[::192.168.0.1]:1",
            "[::1]:1",
            "[fc00::1]:1",
            "[fe80::1]:1",
            "[64:ff9b::7f00:1]:1",
            "[2001:db8::1]:1",
            "[2002:7f00:0001::1]:1",
        ] {
            assert!(
                !super::super::same_or_public(origin, addr.parse().unwrap()),
                "{addr}"
            );
        }
        let lan = "192.168.3.10:3478".parse().unwrap();
        assert!(super::super::same_or_public(
            lan,
            "192.168.3.12:42".parse().unwrap()
        ));
        assert!(!super::super::same_or_public(
            lan,
            "192.168.4.12:42".parse().unwrap()
        ));
        assert!(super::super::same_or_public(lan, origin));
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert_ne!(rendezvous_target(&a, &b), a);
        assert_ne!(rendezvous_target(&a, &b), rendezvous_target(&a, &[3; 32]));
        assert_ne!(rendezvous_target(&a, &b), rendezvous_target(&b, &a));
    }
}
