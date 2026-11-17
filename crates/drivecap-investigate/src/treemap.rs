//! Squarified treemap layout (Bruls, Huizing, van Wijk 2000). Pure: plain
//! rectangles in, plain rectangles out.

/// An axis-aligned rectangle: top-left corner and size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left.
    pub x: f32,
    /// Top.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl Rect {
    /// A rectangle.
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }

    /// Its area.
    pub fn area(&self) -> f32 {
        self.w * self.h
    }
}

/// Lay `items` (`(id, size)`) out in `rect`, each box's area proportional
/// to its size, boxes as close to square as the algorithm gets. Items of
/// size 0 are skipped; the boxes tile `rect` exactly.
pub fn squarify(items: &[(u32, u64)], rect: Rect) -> Vec<(u32, Rect)> {
    let mut sized: Vec<(u32, u64)> = items.iter().copied().filter(|i| i.1 > 0).collect();
    let total: u64 = sized.iter().map(|i| i.1).sum();
    if total == 0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return Vec::new();
    }
    sized.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let scale = f64::from(rect.area()) / total as f64;
    let areas: Vec<(u32, f64)> = sized
        .iter()
        .map(|&(id, s)| (id, s as f64 * scale))
        .collect();
    let mut out = Vec::with_capacity(areas.len());
    let mut free = rect;
    let mut row: Vec<(u32, f64)> = Vec::new();
    for (i, &item) in areas.iter().enumerate() {
        let side = f64::from(free.w.min(free.h));
        let mut with = row.clone();
        with.push(item);
        if row.is_empty() || worst(&with, side) <= worst(&row, side) {
            row = with;
        } else {
            free = lay_row(&row, free, false, &mut out);
            row = vec![item];
        }
        if i + 1 == areas.len() {
            lay_row(&row, free, true, &mut out);
        }
    }
    out
}

/// The worst aspect ratio of `row` laid along a side of length `side`.
fn worst(row: &[(u32, f64)], side: f64) -> f64 {
    let s: f64 = row.iter().map(|r| r.1).sum();
    let max = row.iter().map(|r| r.1).fold(0.0, f64::max);
    let min = row.iter().map(|r| r.1).fold(f64::INFINITY, f64::min);
    if s <= 0.0 || min <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = s * s;
    let side2 = side * side;
    (side2 * max / s2).max(s2 / (side2 * min))
}

/// Lay `row` as a strip along the short side of `free`; the rest of
/// `free`. `last` = the strip takes all of `free` (no rounding gap).
fn lay_row(row: &[(u32, f64)], free: Rect, last: bool, out: &mut Vec<(u32, Rect)>) -> Rect {
    let sum: f64 = row.iter().map(|r| r.1).sum();
    let vertical = free.w >= free.h; // strip on the left, boxes stacked down
    let long = f64::from(if vertical { free.h } else { free.w });
    let thick = if last || long <= 0.0 {
        f64::from(if vertical { free.w } else { free.h })
    } else {
        (sum / long).min(f64::from(if vertical { free.w } else { free.h }))
    } as f32;
    let mut pos = 0.0f32;
    for (i, &(id, a)) in row.iter().enumerate() {
        let len = if i + 1 == row.len() {
            (if vertical { free.h } else { free.w }) - pos
        } else {
            (a / sum * long) as f32
        };
        let r = if vertical {
            Rect::new(free.x, free.y + pos, thick, len)
        } else {
            Rect::new(free.x + pos, free.y, len, thick)
        };
        out.push((id, r));
        pos += len;
    }
    if vertical {
        Rect::new(free.x + thick, free.y, free.w - thick, free.h)
    } else {
        Rect::new(free.x, free.y + thick, free.w, free.h - thick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Rect = Rect {
        x: 10.0,
        y: 20.0,
        w: 600.0,
        h: 400.0,
    };

    fn items() -> Vec<(u32, u64)> {
        vec![
            (1, 600),
            (2, 600),
            (3, 400),
            (4, 200),
            (5, 200),
            (6, 100),
            (7, 50),
            (8, 1),
        ]
    }

    #[test]
    fn squarify_areas_proportional() {
        let its = items();
        let total: u64 = its.iter().map(|i| i.1).sum();
        let out = squarify(&its, R);
        assert_eq!(out.len(), its.len());
        for (id, r) in &out {
            let size = its.iter().find(|i| i.0 == *id).unwrap().1;
            let want = size as f32 / total as f32 * R.area();
            assert!(
                (r.area() - want).abs() <= want * 0.01 + 0.5,
                "id {id}: {} vs {want}",
                r.area()
            );
        }
    }

    #[test]
    fn squarify_fills_rect_no_overlap() {
        let out = squarify(&items(), R);
        let sum: f32 = out.iter().map(|(_, r)| r.area()).sum();
        assert!((sum - R.area()).abs() < 1.0, "tiles the rect: {sum}");
        let eps = 0.01;
        for (i, (_, a)) in out.iter().enumerate() {
            assert!(a.x >= R.x - eps && a.y >= R.y - eps);
            assert!(a.x + a.w <= R.x + R.w + eps && a.y + a.h <= R.y + R.h + eps);
            for (_, b) in &out[i + 1..] {
                let ox = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
                let oy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
                assert!(ox <= eps || oy <= eps, "{a:?} overlaps {b:?}");
            }
        }
        // Squarified: no sliver for the big items.
        let (_, big) = out.iter().find(|(id, _)| *id == 1).unwrap();
        assert!(big.w.max(big.h) / big.w.min(big.h) < 3.0);
    }

    #[test]
    fn zero_size_items_skipped() {
        let out = squarify(&[(1, 0), (2, 10), (3, 0)], R);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], (2, R));
        assert!(squarify(&[(1, 0)], R).is_empty());
        assert!(squarify(&[], R).is_empty());
        assert!(squarify(&[(1, 5)], Rect::new(0.0, 0.0, 0.0, 10.0)).is_empty());
    }
}
