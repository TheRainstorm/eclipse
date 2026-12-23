//! Systematic Cauchy Reed-Solomon FEC over GF(2^8) for native video RTP groups.
//! Recovers multiple consecutive packet drops within a frame group in zero RTT,
//! without waiting for NACK/retransmission.
use bytes::Bytes;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};
use webrtc::rtp::{header::Header, packet::Packet};

pub(super) const PAYLOAD: usize = super::codec::PAYLOAD;
pub(super) const MAX_DATA: usize = 12;
pub(super) const MAX_PARITY: usize = 8;
pub(super) const MAX_WIRE: usize = 15 + MAX_DATA * 2 + PAYLOAD;
const CACHE: usize = 1024;
const PENDING: usize = 128;
const AGE: Duration = Duration::from_millis(200);

// GF(2^8) with primitive polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11D).
const fn build_tables() -> ([u8; 512], [u8; 256]) {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0usize;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    (exp, log)
}

const TABLES: ([u8; 512], [u8; 256]) = build_tables();
const EXP: &[u8; 512] = &TABLES.0;
const LOG: &[u8; 256] = &TABLES.1;

#[inline]
fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        EXP[LOG[a as usize] as usize + LOG[b as usize] as usize]
    }
}

#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    EXP[255 - LOG[a as usize] as usize]
}

#[inline]
fn cauchy_coeff(parity_index: usize, data_index: usize) -> u8 {
    // x_p = parity_index (0..8), y_d = 128 + data_index (128..140); always disjoint.
    gf_inv((parity_index as u8) ^ (128 + data_index as u8))
}

#[inline]
fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, s) in dst.iter_mut().zip(src) {
            *d ^= *s;
        }
        return;
    }
    let log_c = LOG[coeff as usize] as usize;
    for (d, &s) in dst.iter_mut().zip(src) {
        if s != 0 {
            *d ^= EXP[LOG[s as usize] as usize + log_c];
        }
    }
}

/// Invert an `n x n` matrix over GF(2^8) (`n <= MAX_PARITY`).
fn invert_matrix(mut mat: Vec<Vec<u8>>) -> Option<Vec<Vec<u8>>> {
    let n = mat.len();
    let mut inv = vec![vec![0u8; n]; n];
    for (i, row) in inv.iter_mut().enumerate() {
        row[i] = 1;
    }
    for col in 0..n {
        let pivot = (col..n).find(|&r| mat[r][col] != 0)?;
        if pivot != col {
            mat.swap(col, pivot);
            inv.swap(col, pivot);
        }
        let scale = gf_inv(mat[col][col]);
        if scale != 1 {
            for v in &mut mat[col] {
                *v = gf_mul(*v, scale);
            }
            for v in &mut inv[col] {
                *v = gf_mul(*v, scale);
            }
        }
        for row in 0..n {
            if row == col {
                continue;
            }
            let factor = mat[row][col];
            if factor == 0 {
                continue;
            }
            let pivot_mat = mat[col].clone();
            let pivot_inv = inv[col].clone();
            gf_mul_add_slice(&mut mat[row], &pivot_mat, factor);
            gf_mul_add_slice(&mut inv[row], &pivot_inv, factor);
        }
    }
    Some(inv)
}

#[derive(Clone, Debug)]
pub(super) struct Parity {
    pub base: u16,
    pub timestamp: u32,
    pub data_count: u8,
    pub parity_count: u8,
    pub parity_index: u8,
    pub markers: u16,
    pub lengths: Vec<u16>,
    pub shard: Bytes,
}

impl Parity {
    pub fn encode(&self) -> Bytes {
        let mut bytes = Vec::with_capacity(15 + self.lengths.len() * 2 + self.shard.len());
        bytes.extend_from_slice(b"EFP2");
        bytes.extend_from_slice(&self.base.to_be_bytes());
        bytes.extend_from_slice(&self.timestamp.to_be_bytes());
        bytes.push(self.data_count);
        bytes.push(self.parity_count);
        bytes.push(self.parity_index);
        bytes.extend_from_slice(&self.markers.to_be_bytes());
        for length in &self.lengths {
            bytes.extend_from_slice(&length.to_be_bytes());
        }
        bytes.extend_from_slice(&self.shard);
        bytes.into()
    }

    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_WIRE || bytes.len() < 15 || bytes.get(..4) != Some(b"EFP2") {
            return None;
        }
        let base = u16::from_be_bytes(bytes.get(4..6)?.try_into().ok()?);
        let timestamp = u32::from_be_bytes(bytes.get(6..10)?.try_into().ok()?);
        let data_count = *bytes.get(10)?;
        let parity_count = *bytes.get(11)?;
        let parity_index = *bytes.get(12)?;
        let markers = u16::from_be_bytes(bytes.get(13..15)?.try_into().ok()?);
        let k = usize::from(data_count);
        let m = usize::from(parity_count);
        if !(1..=MAX_DATA).contains(&k)
            || !(1..=MAX_PARITY).contains(&m)
            || usize::from(parity_index) >= m
        {
            return None;
        }
        if (u32::from(markers) >> k) != 0 {
            return None;
        }
        if markers != 0 && markers != (1u16 << (k - 1)) {
            return None;
        }
        let meta_end = 15 + k * 2;
        let lengths: Vec<u16> = bytes
            .get(15..meta_end)?
            .chunks_exact(2)
            .map(|v| u16::from_be_bytes([v[0], v[1]]))
            .collect();
        if lengths.iter().any(|&n| n == 0 || usize::from(n) > PAYLOAD) {
            return None;
        }
        let shard = bytes.get(meta_end..)?;
        if shard.len() != usize::from(*lengths.iter().max()?) {
            return None;
        }
        Some(Self {
            base,
            timestamp,
            data_count,
            parity_count,
            parity_index,
            markers,
            lengths,
            shard: Bytes::copy_from_slice(shard),
        })
    }
}

pub(super) fn parity_shards_for(data_count: usize, fec_percent: u8) -> usize {
    if data_count == 0 || fec_percent == 0 {
        return 0;
    }
    let pct = usize::from(fec_percent.min(50));
    ((data_count * pct).div_ceil(100)).clamp(1, MAX_PARITY)
}

#[derive(Default)]
pub(super) struct Encoder {
    packets: Vec<Packet>,
}

impl Encoder {
    pub fn push(&mut self, packet: &Packet, fec_percent: u8) -> Vec<Bytes> {
        if fec_percent == 0 || packet.payload.is_empty() || packet.payload.len() > PAYLOAD {
            self.packets.clear();
            return Vec::new();
        }
        if self.packets.last().is_some_and(|last| {
            last.header.timestamp != packet.header.timestamp
                || last.header.sequence_number.wrapping_add(1) != packet.header.sequence_number
        }) {
            self.packets.clear();
        }
        self.packets.push(packet.clone());
        if self.packets.len() < MAX_DATA && !packet.header.marker {
            return Vec::new();
        }
        let packets = std::mem::take(&mut self.packets);
        let k = packets.len();
        let m = parity_shards_for(k, fec_percent);
        if m == 0 {
            return Vec::new();
        }
        let max_len = packets.iter().map(|p| p.payload.len()).max().unwrap_or(0);
        if max_len == 0 {
            return Vec::new();
        }
        let lengths: Vec<u16> = packets.iter().map(|p| p.payload.len() as u16).collect();
        let mut markers = 0u16;
        for (i, p) in packets.iter().enumerate() {
            if p.header.marker {
                markers |= 1u16 << i;
            }
        }
        let base = packets[0].header.sequence_number;
        let timestamp = packets[0].header.timestamp;
        let mut out = Vec::with_capacity(m);
        for p_idx in 0..m {
            let mut shard = vec![0u8; max_len];
            for (d_idx, pkt) in packets.iter().enumerate() {
                let coeff = cauchy_coeff(p_idx, d_idx);
                gf_mul_add_slice(&mut shard, &pkt.payload, coeff);
            }
            out.push(
                Parity {
                    base,
                    timestamp,
                    data_count: k as u8,
                    parity_count: m as u8,
                    parity_index: p_idx as u8,
                    markers,
                    lengths: lengths.clone(),
                    shard: shard.into(),
                }
                .encode(),
            );
        }
        out
    }
}

struct Group {
    base: u16,
    timestamp: u32,
    data_count: usize,
    parity_count: usize,
    markers: u16,
    lengths: Vec<u16>,
    parities: HashMap<u8, Bytes>,
    created: Instant,
}

#[derive(Default)]
pub(super) struct Decoder {
    source: Option<(u32, u8)>,
    packets: HashMap<(u16, u32), (Packet, Instant)>,
    order: VecDeque<((u16, u32), Instant)>,
    groups: VecDeque<Group>,
    completed: HashMap<(u16, u32), Instant>,
    completed_order: VecDeque<((u16, u32), Instant)>,
}

impl Decoder {
    pub fn source(&mut self, ssrc: u32, payload: u8) {
        if self.source != Some((ssrc, payload)) {
            if self.source.is_some() {
                self.groups.clear();
                self.completed.clear();
                self.completed_order.clear();
            }
            self.packets.clear();
            self.order.clear();
            self.source = Some((ssrc, payload));
        }
    }

    fn expire(&mut self, now: Instant) {
        while self
            .order
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) > AGE || self.order.len() > CACHE)
        {
            let (key, at) = self.order.pop_front().unwrap();
            if self
                .packets
                .get(&key)
                .is_some_and(|(_, stored)| *stored == at)
            {
                self.packets.remove(&key);
            }
        }
        while self
            .completed_order
            .front()
            .is_some_and(|(_, at)| {
                now.duration_since(*at) > AGE || self.completed_order.len() > CACHE
            })
        {
            let (key, at) = self.completed_order.pop_front().unwrap();
            if self.completed.get(&key) == Some(&at) {
                self.completed.remove(&key);
            }
        }
        self.groups
            .retain(|g| now.duration_since(g.created) <= AGE);
    }

    fn cache(&mut self, packet: Packet, now: Instant) {
        let key = (packet.header.sequence_number, packet.header.timestamp);
        if self.packets.contains_key(&key) {
            return;
        }
        self.packets.insert(key, (packet, now));
        self.order.push_back((key, now));
        self.expire(now);
    }

    pub fn packet(&mut self, packet: &Packet, now: Instant) -> Vec<Packet> {
        if self.source != Some((packet.header.ssrc, packet.header.payload_type))
            || packet.payload.is_empty()
            || packet.payload.len() > PAYLOAD
        {
            return Vec::new();
        }
        self.expire(now);
        self.cache(packet.clone(), now);
        self.recover(now)
    }

    pub fn parity(&mut self, parity: Parity, now: Instant) -> Vec<Packet> {
        self.expire(now);
        let group_key = (parity.base, parity.timestamp);
        if self.completed.contains_key(&group_key) {
            return Vec::new();
        }
        if let Some(existing) = self
            .groups
            .iter_mut()
            .find(|g| g.base == parity.base && g.timestamp == parity.timestamp)
        {
            if existing.data_count != usize::from(parity.data_count)
                || existing.parity_count != usize::from(parity.parity_count)
                || existing.markers != parity.markers
                || existing.lengths != parity.lengths
            {
                return Vec::new();
            }
            existing
                .parities
                .entry(parity.parity_index)
                .or_insert(parity.shard);
        } else {
            if self.groups.len() >= PENDING {
                self.groups.pop_front();
            }
            let mut parities = HashMap::new();
            parities.insert(parity.parity_index, parity.shard);
            self.groups.push_back(Group {
                base: parity.base,
                timestamp: parity.timestamp,
                data_count: usize::from(parity.data_count),
                parity_count: usize::from(parity.parity_count),
                markers: parity.markers,
                lengths: parity.lengths,
                parities,
                created: now,
            });
        }
        self.recover(now)
    }

    fn mark_completed(&mut self, key: (u16, u32), now: Instant) {
        self.completed.insert(key, now);
        self.completed_order.push_back((key, now));
    }

    fn recover(&mut self, now: Instant) -> Vec<Packet> {
        let Some((ssrc, payload_type)) = self.source else {
            return Vec::new();
        };
        let mut ready = Vec::new();
        let mut keep = VecDeque::new();
        while let Some(group) = self.groups.pop_front() {
            let mut missing = Vec::new();
            let mut valid = true;
            for (idx, &len) in group.lengths.iter().enumerate() {
                let seq = group.base.wrapping_add(idx as u16);
                if let Some((packet, _)) = self.packets.get(&(seq, group.timestamp)) {
                    if packet.payload.len() != usize::from(len)
                        || packet.header.marker != (group.markers & (1u16 << idx) != 0)
                    {
                        valid = false;
                        break;
                    }
                } else {
                    missing.push(idx);
                }
            }
            if !valid {
                continue;
            }
            if missing.is_empty() {
                self.mark_completed((group.base, group.timestamp), now);
                continue;
            }
            let r = missing.len();
            if group.parities.len() < r {
                keep.push_back(group);
                continue;
            }
            let mut parity_indices: Vec<u8> = group.parities.keys().copied().collect();
            parity_indices.sort_unstable();
            parity_indices.truncate(r);
            let max_len = usize::from(*group.lengths.iter().max().unwrap_or(&0));

            // Build RHS = parity_shard[p] ^ sum_{d present} M[p, d] * data[d]
            let mut rhs = Vec::with_capacity(r);
            let mut matrix = vec![vec![0u8; r]; r];
            for (row, &p_idx) in parity_indices.iter().enumerate() {
                let mut acc = group.parities[&p_idx].to_vec();
                for d_idx in 0..group.data_count {
                    let seq = group.base.wrapping_add(d_idx as u16);
                    if let Some((packet, _)) = self.packets.get(&(seq, group.timestamp)) {
                        let coeff = cauchy_coeff(usize::from(p_idx), d_idx);
                        gf_mul_add_slice(&mut acc, &packet.payload, coeff);
                    }
                }
                for (col, &m_idx) in missing.iter().enumerate() {
                    matrix[row][col] = cauchy_coeff(usize::from(p_idx), m_idx);
                }
                rhs.push(acc);
            }
            let Some(inv) = invert_matrix(matrix) else {
                continue;
            };

            let mut recovered_group = Vec::with_capacity(r);
            let mut padding_ok = true;
            for (j, &m_idx) in missing.iter().enumerate() {
                let mut data = vec![0u8; max_len];
                for (i, rhs_row) in rhs.iter().enumerate() {
                    gf_mul_add_slice(&mut data, rhs_row, inv[j][i]);
                }
                let length = usize::from(group.lengths[m_idx]);
                if data[length..].iter().any(|&v| v != 0) {
                    padding_ok = false;
                    break;
                }
                data.truncate(length);
                recovered_group.push(Packet {
                    header: Header {
                        version: 2,
                        ssrc,
                        payload_type,
                        sequence_number: group.base.wrapping_add(m_idx as u16),
                        timestamp: group.timestamp,
                        marker: group.markers & (1u16 << m_idx) != 0,
                        ..Default::default()
                    },
                    payload: data.into(),
                });
            }
            if !padding_ok {
                continue;
            }
            self.mark_completed((group.base, group.timestamp), now);
            for pkt in recovered_group {
                self.cache(pkt.clone(), now);
                ready.push(pkt);
            }
        }
        self.groups = keep;
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_group(base: u16, count: usize, timestamp: u32) -> Vec<Packet> {
        (0..count)
            .map(|i| Packet {
                header: Header {
                    version: 2,
                    ssrc: 777,
                    payload_type: 102,
                    sequence_number: base.wrapping_add(i as u16),
                    timestamp,
                    marker: i + 1 == count,
                    ..Default::default()
                },
                payload: (0..(if i + 1 == count { 317 } else { 1000 }))
                    .map(|j| ((i * 37 + j * 13 + 7) & 0xff) as u8)
                    .collect::<Vec<_>>()
                    .into(),
            })
            .collect()
    }

    #[test]
    fn rs_recovers_consecutive_multi_packet_burst_loss_at_20_30_and_50_percent() {
        for (fec_pct, drop_indices) in [
            (20u8, vec![2, 3]),             // 10 packets -> 2 parity, recovers 2 consecutive drops
            (30u8, vec![1, 2, 3]),          // 10 packets -> 3 parity, recovers 3 consecutive drops
            (50u8, vec![0, 1, 4, 5, 9]),    // 10 packets -> 5 parity, recovers 5 drops incl. last
        ] {
            for base in [10u16, 65532u16] {
                let packets = sample_group(base, 10, 42000);
                let mut enc = Encoder::default();
                let mut parities = Vec::new();
                for pkt in &packets {
                    parities.extend(enc.push(pkt, fec_pct));
                }
                assert_eq!(parities.len(), parity_shards_for(10, fec_pct));
                assert!(parities.len() >= drop_indices.len());

                let mut dec = Decoder::default();
                dec.source(777, 102);
                let now = Instant::now();
                let mut recovered = Vec::new();
                for (i, pkt) in packets.iter().enumerate() {
                    if !drop_indices.contains(&i) {
                        recovered.extend(dec.packet(pkt, now));
                    }
                }
                assert!(recovered.is_empty());
                for raw in &parities {
                    recovered.extend(dec.parity(Parity::parse(raw).unwrap(), now));
                }
                recovered.sort_by_key(|p| {
                    p.header.sequence_number.wrapping_sub(base)
                });
                let expected: Vec<Packet> =
                    drop_indices.iter().map(|&i| packets[i].clone()).collect();
                assert_eq!(recovered, expected);
            }
        }
    }

    #[test]
    fn rs_protects_single_packet_frame_and_handles_early_parity_arrival() {
        let packets = sample_group(100, 1, 9000);
        let mut enc = Encoder::default();
        let parities = enc.push(&packets[0], 20);
        assert_eq!(parities.len(), 1);
        let mut dec = Decoder::default();
        dec.source(777, 102);
        let recovered = dec.parity(Parity::parse(&parities[0]).unwrap(), Instant::now());
        assert_eq!(recovered, packets);
    }

    #[test]
    fn rs_rejects_corrupted_parity_padding_and_truncated_wire_frames() {
        let packets = sample_group(5, 4, 1234);
        let mut enc = Encoder::default();
        let mut parities = Vec::new();
        for pkt in &packets {
            parities.extend(enc.push(pkt, 30));
        }
        assert!(!parities.is_empty());
        for len in 0..parities[0].len() {
            assert!(Parity::parse(&parities[0][..len]).is_none());
        }
        let mut corrupted = parities[0].to_vec();
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        let mut dec = Decoder::default();
        dec.source(777, 102);
        let now = Instant::now();
        for pkt in &packets[..3] {
            dec.packet(pkt, now);
        }
        // Last packet is shorter (317 < 1000), so flipping the last parity byte violates zero-padding.
        assert!(dec
            .parity(Parity::parse(&corrupted).unwrap(), now)
            .is_empty());
    }
}
