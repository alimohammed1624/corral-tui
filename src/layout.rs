use crate::backend::{Axis, Id, Layout};
use ratatui::layout::Rect;

#[derive(Default, Debug)]
pub struct Tiles {
    pub panes: Vec<(Id, Rect)>,
    pub dividers: Vec<Divider>,
}
#[derive(Clone, Debug)]
pub struct Divider {
    pub id: Id,
    pub axis: Axis,
    pub area: Rect,
    pub hit: Rect,
}
impl Divider {
    pub fn ratio(&self, x: u16, y: u16) -> u16 {
        let (pos, len) = match self.axis {
            Axis::Columns => (x.saturating_sub(self.area.x), self.area.width),
            Axis::Rows => (y.saturating_sub(self.area.y), self.area.height),
        };
        (u32::from(pos) * 1000 / u32::from(len.max(1))).clamp(50, 950) as u16
    }
}

impl Tiles {
    pub fn new(root: &Layout, area: Rect, focus: &Id, zoom: bool) -> Self {
        let mut result = Self::default();
        if zoom {
            result.panes.push((focus.clone(), area))
        } else {
            result.walk(root, area, focus)
        }
        result
    }
    fn walk(&mut self, node: &Layout, area: Rect, focus: &Id) {
        match node {
            Layout::Leaf(p) => self.panes.push((p.id.clone(), area)),
            Layout::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let (len, min) = match axis {
                    Axis::Columns => (area.width, 6),
                    Axis::Rows => (area.height, 3),
                };
                if len < min * 2 {
                    let keep = if second.panes().iter().any(|p| &p.id == focus) {
                        second
                    } else {
                        first
                    };
                    return self.walk(keep, area, focus);
                }
                let n = ((u32::from(len) * u32::from((*ratio).min(1000)) / 1000) as u16)
                    .clamp(min, len - min);
                let (a, b, hit) = match axis {
                    Axis::Columns => (
                        Rect { width: n, ..area },
                        Rect {
                            x: area.x + n,
                            width: len - n,
                            ..area
                        },
                        Rect {
                            x: area.x + n - 1,
                            width: 2,
                            ..area
                        },
                    ),
                    Axis::Rows => (
                        Rect { height: n, ..area },
                        Rect {
                            y: area.y + n,
                            height: len - n,
                            ..area
                        },
                        Rect {
                            y: area.y + n - 1,
                            height: 2,
                            ..area
                        },
                    ),
                };
                self.dividers.push(Divider {
                    id: id.clone(),
                    axis: *axis,
                    area,
                    hit,
                });
                self.walk(first, a, focus);
                self.walk(second, b, focus);
            }
        }
    }
}
