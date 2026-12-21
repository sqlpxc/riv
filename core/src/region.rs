use crate::{Size, STRIP};

/// Conservative, nonempty half-open pixel bounds on the current RGB display.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Region {
    pub left: usize,
    pub top: usize,
    pub right: usize,
    pub bottom: usize,
}

impl Region {
    pub fn full(size: Size) -> Self {
        Self {
            left: 0,
            top: 0,
            right: size.w,
            bottom: size.h,
        }
    }

    pub(crate) fn strip(size: Size, i: usize) -> Self {
        Self {
            top: i * STRIP,
            bottom: ((i + 1) * STRIP).min(size.h),
            ..Self::full(size)
        }
    }

    pub(crate) fn include(rect: &mut Option<Self>, x: usize, y: usize, n: usize) {
        match rect {
            Some(r) => {
                r.left = r.left.min(x);
                r.right = r.right.max(x + n);
                r.top = r.top.min(y);
                r.bottom = r.bottom.max(y + 1);
            }
            None => {
                *rect = Some(Self {
                    left: x,
                    top: y,
                    right: x + n,
                    bottom: y + 1,
                })
            }
        }
    }

    pub fn pixels(self) -> usize {
        (self.right - self.left) * (self.bottom - self.top)
    }

    pub(crate) fn append(self, list: &mut Vec<Self>) {
        if let Some(last) = list.last_mut() {
            if last.bottom == self.top && last.left == self.left && last.right == self.right {
                last.bottom = self.bottom;
                return;
            }
        }
        list.push(self);
    }

    pub(crate) fn copy(self, w: usize, src: &[u8], dst: &mut [u8]) {
        if self.right - self.left == w {
            let r = self.top * w * 3..self.bottom * w * 3;
            dst[r.clone()].copy_from_slice(&src[r]);
        } else {
            for y in self.top..self.bottom {
                let r = (y * w + self.left) * 3..(y * w + self.right) * 3;
                dst[r.clone()].copy_from_slice(&src[r]);
            }
        }
    }
}
