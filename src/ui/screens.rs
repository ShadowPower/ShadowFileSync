//! Follow wx+/window_tools.h: keep a spanning window if its center and
//! title bar are reachable, otherwise center it on the current display.
use super::*;

fn placement(
    window: &WindowLayout,
    saved_scale: u16,
    pos: [i32; 2],
    areas: impl Iterator<Item = (cpui::Rect, u16)>,
    fallback: (cpui::Rect, u16),
) -> ([f32; 2], [f32; 2]) {
    let [x, y] = pos.map(|v| v as f32);
    let [w, h] = window.size(saved_scale).map(|v| v as f32);
    let (mut left, mut top, mut right, mut bottom) = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    let mut target = None;
    for (area, scale) in areas {
        left = left.min(area.x);
        top = top.min(area.y);
        right = right.max(area.right());
        bottom = bottom.max(area.bottom());
        if area.contains(x + w / 2., y + h / 2.) && y >= area.y - 5. {
            target = Some((area, scale));
        }
    }
    if let Some((area, scale)) = target {
        let [w, h] = window.size(scale).map(|v| v as f32);
        let w = w.min((right - left).max(960.));
        let h = h.min((bottom - top).max(620.));
        // A different DPI profile may have a different saved size.
        if area.contains(x + w / 2., y + h / 2.) {
            return ([x, y], [w, h]);
        }
    }
    let (area, scale) = target.unwrap_or(fallback);
    let [w, h] = window.size(scale).map(|v| v as f32);
    let w = w.min(area.w.max(960.));
    let h = h.min(area.h.max(620.));
    let x = area.x + ((area.w - w) / 2.).max(0.);
    let y = area.y + ((area.h - h) / 2.).max(0.);
    ([x.round(), y.round()], [w, h])
}

pub(super) fn restore(ui: &mut Ui<'_>, window: &WindowLayout, scale: u16) -> bool {
    let saved_scale = if window.positions.contains_key(&window.scale) {
        window.scale
    } else {
        scale
    };
    let Some(&pos) = window.positions.get(&saved_scale) else {
        return false;
    };
    let screens = ui.monitors();
    let Some(current) = ui
        .window_monitor()
        .or_else(|| screens.iter().find(|m| m.primary).copied())
        .or_else(|| screens.first().copied())
    else {
        return false;
    };
    let geometry = |m: &cpui::Monitor| (m.work_area, (m.scale * 100.).round() as u16);
    let ([x, y], [w, h]) = placement(
        window,
        saved_scale,
        pos,
        screens.iter().map(geometry),
        geometry(&current),
    );
    ui.set_window_size(w, h);
    ui.set_window_position(x, y);
    true
}

#[test]
fn restores_negative_origins_and_fits_smaller_replacement_display() {
    let left = (
        cpui::Rect {
            x: -1920.,
            y: -120.,
            w: 1920.,
            h: 1080.,
        },
        100,
    );
    let laptop = (
        cpui::Rect {
            x: 0.,
            y: 32.,
            w: 1280.,
            h: 740.,
        },
        200,
    );
    let mut window = WindowLayout::default();
    window.sizes.insert(100, [1200, 720]);
    window.sizes.insert(200, [1000, 650]);
    let both = [left, laptop];
    let place = |pos| placement(&window, 100, pos, both.into_iter(), laptop);
    assert_eq!(place([-1800, -80]), ([-1800., -80.], [1200., 720.]));
    // The top left is on the left screen but the center is on the laptop.
    assert_eq!(place([-200, 80]), ([-200., 80.], [1000., 650.]));
    assert_eq!(place([50, 27]).0, [50., 27.]);
    assert_eq!(place([50, 26]).0, [140., 77.]);
    assert_eq!(place([1150, 300]).0, [140., 77.]);
    assert_eq!(
        placement(&window, 100, [-1800, -80], [laptop].into_iter(), laptop).0,
        [140., 77.]
    );
    window.sizes.insert(100, [2400, 900]);
    assert_eq!(
        placement(&window, 100, [-1600, 0], both.into_iter(), laptop),
        ([-1600., 0.], [2400., 900.])
    );
    window.sizes.insert(200, [1600, 900]);
    assert_eq!(
        placement(&window, 100, [-1800, -80], [laptop].into_iter(), laptop),
        ([0., 32.], [1280., 740.])
    );
}
