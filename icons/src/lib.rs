//! CPUI 0.4 stroke adapter for the Lucide SVGs used by ShadowFileSync.
#![allow(clippy::excessive_precision)]
pub const GRID: f32 = 24.;
pub const STROKE_WIDTH: f32 = 2.;
pub type Point = (f32, f32);
pub enum Category {}
pub enum Shape {
    Line {
        from: Point,
        to: Point,
    },
    Circle {
        center: Point,
        radius: f32,
    },
    Arc {
        center: Point,
        radius: f32,
        start: f32,
        end: f32,
    },
}
pub struct Shapes(&'static [Shape]);
impl Shapes {
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl IntoIterator for &Shapes {
    type Item = &'static Shape;
    type IntoIter = std::slice::Iter<'static, Shape>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
#[derive(Clone, Copy)]
pub struct Placement {
    pub side: f32,
    pub offset: Point,
}
impl IconName {
    pub fn placement(self, side: f32, _: f32) -> Placement {
        Placement {
            side,
            offset: (0., 0.),
        }
    }
}
include!(concat!(env!("OUT_DIR"), "/icons.rs"));
pub const PAUSED: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/paused.png"));
pub const TRAY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/tray.png"));
