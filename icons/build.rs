// Convert the upstream SVGs once at build time. CPUI paints these vectors in
// each widget's actual foreground colour, including hover and disabled states.
use kurbo::{BezPath, PathEl};
use lucide_static_svg::Icon;
use resvg::{
    tiny_skia::{self, PathSegment},
    usvg,
};
use std::{fmt::Write, fs, path::PathBuf};

fn strokes(icon: Icon, tolerance: f64) -> Vec<String> {
    let tree = usvg::Tree::from_data(icon.svg_bytes(), &Default::default()).unwrap();
    let mut lines = Vec::new();
    for node in tree.root().children() {
        let usvg::Node::Path(path) = node else {
            panic!("unexpected SVG group: {icon}")
        };
        assert!(path.abs_transform().is_identity());
        let mut curve = BezPath::new();
        let pt = |p: tiny_skia::Point| (p.x as f64, p.y as f64);
        for segment in path.data().segments() {
            match segment {
                PathSegment::MoveTo(p) => curve.move_to(pt(p)),
                PathSegment::LineTo(p) => curve.line_to(pt(p)),
                PathSegment::QuadTo(a, b) => curve.quad_to(pt(a), pt(b)),
                PathSegment::CubicTo(a, b, c) => curve.curve_to(pt(a), pt(b), pt(c)),
                PathSegment::Close => curve.close_path(),
            }
        }
        for seg in curve.segments() {
            // Keep circular curves as arcs, especially at high DPI. SVG
            // parsers represent these by cubic segments of at most 90°.
            use kurbo::{ParamCurve, PathSeg};
            if let PathSeg::Cubic(c) = seg {
                let chord = c.p3 - c.p0;
                let normal = (c.p1 - c.p0).turn_90();
                let denom = 2. * chord.dot(normal);
                if denom.abs() > 1e-9 {
                    let center = c.p0 + normal * (chord.hypot2() / denom);
                    let radius = center.distance(c.p0);
                    let a = c.p0 - center;
                    let b = c.p3 - center;
                    if radius < 32.
                        && a.dot(b) >= -0.001
                        && (1..8).all(|i| {
                            (c.eval(i as f64 / 8.).distance(center) - radius).abs() < 0.005
                        })
                    {
                        let (a, b) = if a.cross(b) < 0. { (b, a) } else { (a, b) };
                        let start = a.atan2().to_degrees();
                        let end = start + a.cross(b).atan2(a.dot(b)).to_degrees();
                        lines.push(format!("Shape::Arc{{center:({:.5},{:.5}),radius:{radius:.5},start:{start:.5},end:{end:.5}}}",center.x,center.y));
                        continue;
                    }
                }
            }
            let mut prev = seg.start();
            kurbo::flatten([PathEl::MoveTo(prev), seg.as_path_el()], tolerance, |el| {
                if let PathEl::LineTo(to) = el {
                    lines.push(format!(
                        "Shape::Line{{from:({:.5},{:.5}),to:({:.5},{:.5})}}",
                        prev.x, prev.y, to.x, to.y
                    ));
                    prev = to;
                }
            });
        }
    }
    lines
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let icons = [
        ("Alert", Icon::CircleExclamationPoint),
        ("Archive", Icon::Archive),
        ("ArrowDown", Icon::ArrowDown),
        ("ArrowLeft", Icon::ArrowLeft),
        ("ArrowLeftRight", Icon::ArrowLeftRight),
        ("ArrowRight", Icon::ArrowRight),
        ("ArrowUp", Icon::ArrowUp),
        ("Calendar", Icon::Calendar),
        ("Check", Icon::Check),
        ("ChevronDown", Icon::ChevronDown),
        ("ChevronLeft", Icon::ChevronLeft),
        ("ChevronRight", Icon::ChevronRight),
        ("ChevronUp", Icon::ChevronUp),
        ("Clock", Icon::Clock),
        ("Close", Icon::X),
        ("CollapseAll", Icon::ChevronsDownUp),
        ("Compare", Icon::GitCompareArrows),
        ("Copy", Icon::Copy),
        ("Database", Icon::Database),
        ("Download", Icon::Download),
        ("Edit", Icon::Pencil),
        ("Error", Icon::CircleX),
        ("ExpandAll", Icon::ChevronsUpDown),
        ("ExternalLink", Icon::ExternalLink),
        ("Eye", Icon::Eye),
        ("EyeOff", Icon::EyeOff),
        ("FileCode", Icon::FileCode),
        ("FileData", Icon::FileChartColumn),
        ("FileImage", Icon::FileImage),
        ("FileOpen", Icon::FileInput),
        ("FileText", Icon::FileText),
        ("Files", Icon::Files),
        ("Filter", Icon::Funnel),
        ("Folder", Icon::Folder),
        ("FolderOpen", Icon::FolderOpen),
        ("Folders", Icon::Folders),
        ("Gear", Icon::Settings),
        ("HardDrive", Icon::HardDrive),
        ("History", Icon::RotateCcw),
        ("Inbox", Icon::Inbox),
        ("Info", Icon::Info),
        ("Keyboard", Icon::Keyboard),
        ("Layers", Icon::Layers),
        ("List", Icon::List),
        ("ListTree", Icon::ListTree),
        ("Laptop", Icon::Laptop),
        ("Link", Icon::Link2),
        ("Minus", Icon::Minus),
        ("Monitor", Icon::Monitor),
        ("Network", Icon::Network),
        ("Radio", Icon::Radio),
        ("Palette", Icon::Palette),
        ("Pause", Icon::Pause),
        ("Play", Icon::Play),
        ("Plus", Icon::Plus),
        ("Replace", Icon::Replace),
        ("Search", Icon::Search),
        ("Settings", Icon::SlidersHorizontal),
        ("ShieldCheck", Icon::ShieldCheck),
        ("Sidebar", Icon::PanelLeft),
        ("Smartphone", Icon::Smartphone),
        ("Sparkle", Icon::Sparkle),
        ("SplitView", Icon::Columns2),
        ("Star", Icon::Star),
        ("Stop", Icon::Square),
        ("Success", Icon::CircleCheck),
        ("Sync", Icon::RefreshCw),
        ("Tablet", Icon::Tablet),
        ("Trash", Icon::Trash),
        ("Undo", Icon::Undo),
        ("Volume", Icon::Volume2),
        ("Warning", Icon::TriangleExclamationPoint),
        ("Zap", Icon::Zap),
    ];
    let mut code =
        String::from("#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)] pub enum IconName {");
    for (name, _) in icons {
        write!(code, "{name},").unwrap();
    }
    code.push_str("} impl IconName {pub fn shapes(self) -> Shapes { Shapes(match self {");
    for (name, icon) in icons {
        // CPUI 0.4 reserves 40 strokes per icon. Fail the build rather than
        // silently losing any paths when the artwork changes.
        let lines = [0.055, 0.09, 0.13, 0.18, 0.24]
            .into_iter()
            .map(|t| strokes(icon, t))
            .find(|s| !s.is_empty() && s.len() <= 40)
            .unwrap_or_else(|| panic!("too complex: {icon}"));
        writeln!(code, "Self::{name} => &[{}],", lines.join(",")).unwrap();
    }
    code.push_str("})}}");
    fs::write(out.join("icons.rs"), code).unwrap();
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let app_svg_path = manifest_dir.join("../assets/shadowfilesync.svg");
    println!("cargo::rerun-if-changed={}", app_svg_path.display());
    let app_svg = fs::read_to_string(&app_svg_path).expect("missing assets/shadowfilesync.svg");
    for (name, svg) in [
        ("tray", app_svg),
        (
            "paused",
            Icon::CirclePause
                .svg_str()
                .replace("currentColor", "#ffbe28"),
        ),
    ] {
        let tree = usvg::Tree::from_str(&svg, &Default::default()).unwrap();
        let mut png = tiny_skia::Pixmap::new(32, 32).unwrap();
        let scale = (32. / tree.size().width()).min(32. / tree.size().height());
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut png.as_mut(),
        );
        png.save_png(out.join(format!("{name}.png"))).unwrap();
    }
}
