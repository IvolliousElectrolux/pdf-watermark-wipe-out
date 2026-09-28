//! PDF 用户空间矩阵. `cm` 的新 CTM = M × 旧 CTM (点先乘旧 CTM).

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn from_points(pts: impl IntoIterator<Item = (f32, f32)>) -> Option<Self> {
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        let mut n = 0;
        for (x, y) in pts {
            if !x.is_finite() || !y.is_finite() {
                continue;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            n += 1;
        }
        if n == 0 {
            return None;
        }
        Some(Self {
            x: min_x,
            y: min_y,
            w: (max_x - min_x).max(0.0),
            h: (max_y - min_y).max(0.0),
        })
    }

    pub fn union(self, other: Self) -> Self {
        Self::from_points([
            (self.x, self.y),
            (self.x + self.w, self.y + self.h),
            (other.x, other.y),
            (other.x + other.w, other.y + other.h),
        ])
        .unwrap_or(self)
    }

    pub fn area(self) -> f32 {
        self.w * self.h
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

pub const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// 列向量约定: `点' = M × CTM × 点`, 返回 M × CTM.
pub fn concat(m: [f32; 6], ctm: [f32; 6]) -> [f32; 6] {
    let (a, b, c, d, e, f) = (m[0], m[1], m[2], m[3], m[4], m[5]);
    let (a2, b2, c2, d2, e2, f2) = (ctm[0], ctm[1], ctm[2], ctm[3], ctm[4], ctm[5]);
    [
        a * a2 + b * c2,
        a * b2 + b * d2,
        c * a2 + d * c2,
        c * b2 + d * d2,
        e * a2 + f * c2 + e2,
        e * b2 + f * d2 + f2,
    ]
}

pub fn apply(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

pub fn translate(x: f32, y: f32) -> [f32; 6] {
    [1.0, 0.0, 0.0, 1.0, x, y]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cm_translates_unit_square() {
        let ctm = concat([1.0, 0.0, 0.0, 1.0, 100.0, 50.0], IDENTITY);
        let (x, y) = apply(ctm, 0.0, 0.0);
        assert!((x - 100.0).abs() < 1e-4);
        assert!((y - 50.0).abs() < 1e-4);
        let (x, y) = apply(ctm, 1.0, 1.0);
        assert!((x - 101.0).abs() < 1e-4);
        assert!((y - 51.0).abs() < 1e-4);
    }
}
