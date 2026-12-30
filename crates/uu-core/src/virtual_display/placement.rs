//! Positions belong to logical display definitions, not Windows route numbers.
use super::{Error, Position, Result, Spec};

fn overlaps(p: Position, s: Spec, other: &(Position, u32, u32)) -> bool {
    let (q, w, h) = *other;
    i64::from(p.x) < i64::from(q.x) + i64::from(w)
        && i64::from(q.x) < i64::from(p.x) + i64::from(s.width)
        && i64::from(p.y) < i64::from(q.y) + i64::from(h)
        && i64::from(q.y) < i64::from(p.y) + i64::from(s.height)
}
fn adjacent(p: Position, s: Spec, other: &(Position, u32, u32)) -> bool {
    let (q, w, h) = *other;
    let horizontal = i64::from(p.x) < i64::from(q.x) + i64::from(w)
        && i64::from(q.x) < i64::from(p.x) + i64::from(s.width);
    let vertical = i64::from(p.y) < i64::from(q.y) + i64::from(h)
        && i64::from(q.y) < i64::from(p.y) + i64::from(s.height);
    (horizontal
        && (i64::from(p.y) + i64::from(s.height) == i64::from(q.y)
            || i64::from(q.y) + i64::from(h) == i64::from(p.y)))
        || (vertical
            && (i64::from(p.x) + i64::from(s.width) == i64::from(q.x)
                || i64::from(q.x) + i64::from(w) == i64::from(p.x)))
}
pub(super) fn choose(
    spec: Spec,
    remembered: Option<Position>,
    rectangles: &[(Position, u32, u32)],
) -> Result<Position> {
    if let Some(position) = remembered {
        if rectangles.iter().all(|r| !overlaps(position, spec, r))
            && (rectangles.is_empty() || rectangles.iter().any(|r| adjacent(position, spec, r)))
        {
            return Ok(position);
        }
    }
    let primary = rectangles.iter().find(|(p, _, _)| p.x == 0 && p.y == 0);
    let mut x = primary.map_or(0, |(_, w, _)| i64::from(*w));
    loop {
        let position = Position {
            x: i32::try_from(x)
                .map_err(|_| Error::Platform("desktop coordinate overflow".into()))?,
            y: 0,
        };
        let collisions: Vec<_> = rectangles
            .iter()
            .filter(|r| overlaps(position, spec, r))
            .collect();
        if collisions.is_empty() {
            return Ok(position);
        }
        x = collisions
            .into_iter()
            .map(|(p, w, _)| i64::from(p.x) + i64::from(*w))
            .max()
            .unwrap();
    }
}

/// Planned desktop coordinates when temporarily replacing one physical monitor
/// with a virtual display of a different resolution/aspect ratio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReplaceLayout {
    pub virtual_pos: Position,
    /// Optional coordinate shifts for surviving monitors (`index` in `others`)
    /// so every monitor remains adjacent with zero overlaps.
    pub neighbor_shifts: Vec<(usize, Position)>,
}

fn to_i32(value: i64) -> Result<i32> {
    i32::try_from(value).map_err(|_| Error::Platform("desktop coordinate overflow".into()))
}

fn rects_overlap(a: (Position, u32, u32), b: (Position, u32, u32)) -> bool {
    i64::from(a.0.x) < i64::from(b.0.x) + i64::from(b.1)
        && i64::from(b.0.x) < i64::from(a.0.x) + i64::from(a.1)
        && i64::from(a.0.y) < i64::from(b.0.y) + i64::from(b.2)
        && i64::from(b.0.y) < i64::from(a.0.y) + i64::from(a.2)
}

fn rects_adjacent(a: (Position, u32, u32), b: (Position, u32, u32)) -> bool {
    let horizontal = i64::from(a.0.x) < i64::from(b.0.x) + i64::from(b.1)
        && i64::from(b.0.x) < i64::from(a.0.x) + i64::from(a.1);
    let vertical = i64::from(a.0.y) < i64::from(b.0.y) + i64::from(b.2)
        && i64::from(b.0.y) < i64::from(a.0.y) + i64::from(a.2);
    (horizontal
        && (i64::from(a.0.y) + i64::from(a.2) == i64::from(b.0.y)
            || i64::from(b.0.y) + i64::from(b.2) == i64::from(a.0.y)))
        || (vertical
            && (i64::from(a.0.x) + i64::from(a.1) == i64::from(b.0.x)
                || i64::from(b.0.x) + i64::from(b.1) == i64::from(a.0.x)))
}

fn clamp_overlap_axis(
    pos: i64,
    size: i64,
    anchor_pos: i64,
    anchor_size: i64,
) -> i64 {
    if pos < anchor_pos + anchor_size && anchor_pos < pos + size {
        pos
    } else if pos + size <= anchor_pos {
        anchor_pos + anchor_size.min(size) - size
    } else {
        anchor_pos
    }
}

fn layout_is_valid(
    virtual_rect: (Position, u32, u32),
    shifted_others: &[(Position, u32, u32)],
) -> bool {
    let mut all = Vec::with_capacity(shifted_others.len() + 1);
    all.push(virtual_rect);
    all.extend_from_slice(shifted_others);
    for i in 0..all.len() {
        for j in (i + 1)..all.len() {
            if rects_overlap(all[i], all[j]) {
                return false;
            }
        }
    }
    if all.len() <= 1 {
        return true;
    }
    // Every monitor must belong to one connected desktop graph.
    let mut visited = vec![false; all.len()];
    let mut stack = vec![0usize];
    visited[0] = true;
    while let Some(u) = stack.pop() {
        for v in 0..all.len() {
            if !visited[v] && rects_adjacent(all[u], all[v]) {
                visited[v] = true;
                stack.push(v);
            }
        }
    }
    visited.into_iter().all(|v| v)
}

/// Computes a non-overlapping, edge-connected replacement layout that places
/// the new virtual display in the exact spatial slot of `replaced` (preserving
/// primary `(0, 0)` when replacing primary, or flush-anchoring against the
/// touching neighbor when replacing a side/top/bottom secondary monitor).
pub(super) fn plan_replacement(
    replaced: (Position, u32, u32),
    new_spec: Spec,
    others: &[(Position, u32, u32)],
) -> Result<ReplaceLayout> {
    if others.is_empty() {
        return Ok(ReplaceLayout {
            virtual_pos: Position { x: 0, y: 0 },
            neighbor_shifts: Vec::new(),
        });
    }

    let (old_pos, old_w, old_h) = replaced;
    let old_x = i64::from(old_pos.x);
    let old_y = i64::from(old_pos.y);
    let old_r = old_x + i64::from(old_w);
    let old_b = old_y + i64::from(old_h);
    let new_w = i64::from(new_spec.width);
    let new_h = i64::from(new_spec.height);
    let dx = new_w - i64::from(old_w);
    let dy = new_h - i64::from(old_h);

    let mut shifted: Vec<(Position, u32, u32)> = others.to_vec();
    let virtual_pos = if old_x == 0 && old_y == 0 {
        // Replacing primary: virtual display keeps (0, 0) as primary.
        for rect in &mut shifted {
            let ox = i64::from(rect.0.x);
            let oy = i64::from(rect.0.y);
            let or = ox + i64::from(rect.1);
            let ob = oy + i64::from(rect.2);
            if ox >= old_r {
                rect.0.x = to_i32(ox + dx)?;
            } else if oy >= old_b && ox < old_r && or > old_x {
                rect.0.y = to_i32(oy + dy)?;
            } else if ob <= old_y && ox < old_r && or > old_x {
                // Above primary: bottom stays flush at y=0.
                let _ = ob;
            }
        }
        Position { x: 0, y: 0 }
    } else {
        // Check which side of `replaced` touches a neighbor in `others`.
        let touches_right = others.iter().find(|r| {
            i64::from(r.0.x) == old_r
                && old_y < i64::from(r.0.y) + i64::from(r.2)
                && i64::from(r.0.y) < old_b
        });
        let touches_left = others.iter().find(|r| {
            i64::from(r.0.x) + i64::from(r.1) == old_x
                && old_y < i64::from(r.0.y) + i64::from(r.2)
                && i64::from(r.0.y) < old_b
        });
        let touches_bottom = others.iter().find(|r| {
            i64::from(r.0.y) == old_b
                && old_x < i64::from(r.0.x) + i64::from(r.1)
                && i64::from(r.0.x) < old_r
        });
        let touches_top = others.iter().find(|r| {
            i64::from(r.0.y) + i64::from(r.2) == old_y
                && old_x < i64::from(r.0.x) + i64::from(r.1)
                && i64::from(r.0.x) < old_r
        });

        // Prefer the edge touching the primary (0, 0) if present, else
        // left (replaced is to the right), right (replaced is to the left),
        // bottom (replaced is above), top (replaced is below).
        let is_primary = |r: &(Position, u32, u32)| r.0.x == 0 && r.0.y == 0;
        let anchor_dir = if touches_left.is_some_and(is_primary) {
            0
        } else if touches_right.is_some_and(is_primary) {
            1
        } else if touches_bottom.is_some_and(is_primary) {
            2
        } else if touches_top.is_some_and(is_primary) {
            3
        } else if touches_left.is_some() {
            0
        } else if touches_right.is_some() {
            1
        } else if touches_bottom.is_some() {
            2
        } else if touches_top.is_some() {
            3
        } else {
            4
        };

        match anchor_dir {
            0 => {
                // Replaced was to the RIGHT of anchor: anchor left edge at old_x.
                let anchor = touches_left.unwrap();
                let vy = clamp_overlap_axis(old_y, new_h, i64::from(anchor.0.y), i64::from(anchor.2));
                for rect in &mut shifted {
                    if i64::from(rect.0.x) >= old_r {
                        rect.0.x = to_i32(i64::from(rect.0.x) + dx)?;
                    }
                }
                Position { x: to_i32(old_x)?, y: to_i32(vy)? }
            }
            1 => {
                // Replaced was to the LEFT of anchor: anchor right edge at old_r.
                let anchor = touches_right.unwrap();
                let vx = old_r - new_w;
                let vy = clamp_overlap_axis(old_y, new_h, i64::from(anchor.0.y), i64::from(anchor.2));
                for rect in &mut shifted {
                    if i64::from(rect.0.x) + i64::from(rect.1) <= old_x {
                        rect.0.x = to_i32(i64::from(rect.0.x) - dx)?;
                    }
                }
                Position { x: to_i32(vx)?, y: to_i32(vy)? }
            }
            2 => {
                // Replaced was ABOVE anchor: anchor bottom edge at old_b.
                let anchor = touches_bottom.unwrap();
                let vx = clamp_overlap_axis(old_x, new_w, i64::from(anchor.0.x), i64::from(anchor.1));
                let vy = old_b - new_h;
                for rect in &mut shifted {
                    if i64::from(rect.0.y) + i64::from(rect.2) <= old_y {
                        rect.0.y = to_i32(i64::from(rect.0.y) - dy)?;
                    }
                }
                Position { x: to_i32(vx)?, y: to_i32(vy)? }
            }
            3 => {
                // Replaced was BELOW anchor: anchor top edge at old_y.
                let anchor = touches_top.unwrap();
                let vx = clamp_overlap_axis(old_x, new_w, i64::from(anchor.0.x), i64::from(anchor.1));
                for rect in &mut shifted {
                    if i64::from(rect.0.y) >= old_b {
                        rect.0.y = to_i32(i64::from(rect.0.y) + dy)?;
                    }
                }
                Position { x: to_i32(vx)?, y: to_i32(old_y)? }
            }
            _ => choose(new_spec, Some(old_pos), others)?,
        }
    };

    let virtual_rect = (virtual_pos, new_spec.width, new_spec.height);
    if layout_is_valid(virtual_rect, &shifted) {
        let neighbor_shifts = others
            .iter()
            .zip(&shifted)
            .enumerate()
            .filter_map(|(i, (orig, next))| (orig.0 != next.0).then_some((i, next.0)))
            .collect();
        return Ok(ReplaceLayout {
            virtual_pos,
            neighbor_shifts,
        });
    }

    // Fallback: keep all surviving monitors untouched and place at nearest valid slot.
    let fallback_pos = choose(new_spec, Some(old_pos), others)?;
    Ok(ReplaceLayout {
        virtual_pos: fallback_pos,
        neighbor_shifts: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_removed_bridge_does_not_restore_an_isolated_rectangle() {
        let screens = [(Position { x: 0, y: 0 }, 1920, 1080)];
        assert_eq!(
            choose(Spec::default(), Some(Position { x: 3840, y: 0 }), &screens).unwrap(),
            Position { x: 1920, y: 0 }
        );
    }
    #[test]
    fn keeps_above_primary_and_adds_new_to_primary_right() {
        let spec = Spec::default();
        let primary = (Position { x: 0, y: 0 }, 3072, 1920);
        let above = (Position { x: 0, y: -1080 }, 1920, 1080);
        assert_eq!(choose(spec, Some(above.0), &[primary]).unwrap(), above.0);
        assert_eq!(
            choose(spec, None, &[primary, above]).unwrap(),
            Position { x: 3072, y: 0 }
        );
        assert_eq!(
            choose(spec, Some(Position { x: 0, y: 0 }), &[primary, above]).unwrap(),
            Position { x: 3072, y: 0 }
        );
    }
    #[test]
    fn restore_off_skips_occupied_right_hand_space_without_touching_other_screens() {
        let screens = [
            (Position { x: 0, y: 0 }, 1920, 1080),
            (Position { x: 1920, y: 0 }, 2560, 1440),
            (Position { x: 9000, y: -2160 }, 3840, 2160),
        ];
        assert_eq!(
            choose(Spec::default(), None, &screens).unwrap(),
            Position { x: 4480, y: 0 }
        );
        assert_eq!(
            choose(Spec::default(), Some(Position { x: -1920, y: 0 }), &screens).unwrap(),
            Position { x: -1920, y: 0 }
        );
    }
    #[test]
    fn replace_layout_matches_physical_position_across_multi_monitor_arrangements() {
        let laptop_16_10 = Spec { width: 2880, height: 1800, refresh_millihz: 120_000, hdr: false };
        let primary = (Position { x: 0, y: 0 }, 2560, 1600);

        // 1. Single monitor -> stays at (0, 0).
        let single = plan_replacement((Position { x: 0, y: 0 }, 1920, 1080), laptop_16_10, &[]).unwrap();
        assert_eq!(single.virtual_pos, Position { x: 0, y: 0 });
        assert!(single.neighbor_shifts.is_empty());

        // 2. External monitor on the RIGHT of primary -> keeps exact (2560, 0).
        let right = plan_replacement((Position { x: 2560, y: 0 }, 1920, 1080), laptop_16_10, &[primary]).unwrap();
        assert_eq!(right.virtual_pos, Position { x: 2560, y: 0 });
        assert!(right.neighbor_shifts.is_empty());

        // 3. External monitor on the LEFT of primary -> right edge anchored at x=0 => x=-2880 (zero overlap!).
        let left = plan_replacement((Position { x: -1920, y: 0 }, 1920, 1080), laptop_16_10, &[primary]).unwrap();
        assert_eq!(left.virtual_pos, Position { x: -2880, y: 0 });
        assert!(left.neighbor_shifts.is_empty());

        // 4. External monitor ABOVE primary -> bottom edge anchored at y=0 => y=-1800.
        let above = plan_replacement((Position { x: 320, y: -1080 }, 1920, 1080), laptop_16_10, &[primary]).unwrap();
        assert_eq!(above.virtual_pos, Position { x: 320, y: -1800 });
        assert!(above.neighbor_shifts.is_empty());

        // 5. External monitor BELOW primary -> top edge anchored at y=1600.
        let below = plan_replacement((Position { x: 0, y: 1600 }, 1920, 1080), laptop_16_10, &[primary]).unwrap();
        assert_eq!(below.virtual_pos, Position { x: 0, y: 1600 });
        assert!(below.neighbor_shifts.is_empty());

        // 6. Primary external monitor replaced while laptop sits on RIGHT -> virtual stays (0, 0), right neighbor shifts to (2880, 0).
        let primary_replaced = plan_replacement(
            (Position { x: 0, y: 0 }, 1920, 1080),
            laptop_16_10,
            &[(Position { x: 1920, y: 0 }, 2560, 1600)],
        ).unwrap();
        assert_eq!(primary_replaced.virtual_pos, Position { x: 0, y: 0 });
        assert_eq!(primary_replaced.neighbor_shifts, vec![(0, Position { x: 2880, y: 0 })]);

        // 7. 3-monitor chain: Left (-1920, 0) + Primary (0, 0) + FarRight (4480, 0), replacing middle-right (2560, 0) shifts FarRight.
        let chain = plan_replacement(
            (Position { x: 2560, y: 0 }, 1920, 1080),
            laptop_16_10,
            &[primary, (Position { x: 4480, y: 0 }, 1920, 1080)],
        ).unwrap();
        assert_eq!(chain.virtual_pos, Position { x: 2560, y: 0 });
        assert_eq!(chain.neighbor_shifts, vec![(1, Position { x: 5440, y: 0 })]);
    }
}
