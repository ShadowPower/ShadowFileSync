//! Render the Finder and Dock iconset from the same artwork as the tray.
use resvg::{tiny_skia, usvg};
use std::path::PathBuf;

fn render(size: u32) -> tiny_skia::Pixmap {
    let tree = usvg::Tree::from_data(
        include_bytes!("../../assets/shadowfilesync.svg"),
        &Default::default(),
    )
    .unwrap();
    // The rounded square occupies 824 of 1024 pixels on the macOS icon grid.
    // Snap both edges to whole pixels so small Finder icons stay crisp.
    let inset = (size * 100 + 512) / 1024;
    let scale = (size - 2 * inset) as f32 / tree.size().width();
    let mut png = tiny_skia::Pixmap::new(size, size).unwrap();
    let transform =
        tiny_skia::Transform::from_scale(scale, scale).post_translate(inset as f32, inset as f32);
    resvg::render(&tree, transform, &mut png.as_mut());
    png
}

fn main() {
    let out = PathBuf::from(std::env::args_os().nth(1).expect("iconset directory"));
    for n in [16, 32, 128, 256, 512] {
        for (size, suffix) in [(n, ""), (2 * n, "@2x")] {
            render(size)
                .save_png(out.join(format!("icon_{n}x{n}{suffix}.png")))
                .unwrap();
        }
    }
}

#[test]
fn macos_icon_has_centered_transparent_margins() {
    for (size, padding) in [
        (16, 2),
        (32, 3),
        (64, 6),
        (128, 13),
        (256, 25),
        (512, 50),
        (1024, 100),
    ] {
        let png = render(size);
        for i in 0..size {
            let visible = (padding..size - padding).contains(&i);
            assert_eq!(png.pixel(i, size / 2).unwrap().alpha() > 127, visible);
            assert_eq!(png.pixel(size / 2, i).unwrap().alpha() > 127, visible);
        }
    }
}
