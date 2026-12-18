//! The main window and all child windows share a single CPUI font set.
//! Resolve the desktop font once at startup, including for the sidebar theme.
use cpui::{FontSet, FontSpec};
use std::sync::LazyLock;

#[cfg(target_os = "linux")]
mod linux;

#[derive(Default, Debug, PartialEq)]
struct DesktopFont {
    family: String,
    // Logical pixels. CPUI additionally applies monitor and accessibility scaling.
    size: Option<f32>,
    weight: Option<u16>,
}

static DESKTOP: LazyLock<DesktopFont> = LazyLock::new(|| {
    #[cfg(target_os = "linux")]
    let font = linux::desktop_font().unwrap_or_default();
    #[cfg(windows)]
    let font = message_font().unwrap_or_default();
    #[cfg(target_os = "macos")]
    let font = system_font();
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let font = DesktopFont::default();
    font
});

pub(super) fn body_size() -> f32 {
    DESKTOP
        .size
        .filter(|v| v.is_finite() && *v > 0.)
        .unwrap_or(14.)
}

pub(super) fn interface() -> FontSet {
    let mut fonts = FontSet::default();
    // Match the active interface language so CJK glyphs match ZhCn/ZhTw/Ja cleanly.
    fonts.cjk_language = crate::i18n::cjk_tag().map(str::to_owned);
    if !DESKTOP.family.is_empty() {
        fonts.ui.push(FontSpec::Name(DESKTOP.family.clone()));
    }
    if let Some(weight @ 1..=1000) = DESKTOP.weight {
        fonts.weights.ui = cpui::FontWeight(weight);
    }
    #[cfg(target_os = "linux")]
    linux::fallbacks(&mut fonts);
    #[cfg(target_os = "macos")]
    {
        let cjk = match crate::i18n::current() {
            crate::i18n::Resolved::ZhTw => "PingFang TC",
            crate::i18n::Resolved::Ja => "Hiragino Sans",
            _ => "PingFang SC",
        };
        fonts
            .ui
            .extend(["SF Pro", cjk].map(|name| FontSpec::Name(name.into())));
    }
    fonts
}

#[cfg(target_os = "macos")]
fn system_font() -> DesktopFont {
    use objc2_app_kit::NSFont;
    let size = NSFont::systemFontSize();
    let family = NSFont::systemFontOfSize(size)
        .familyName()
        .map(|name| name.to_string());
    // Private AppKit names like .AppleSystemUIFont aren't resolvable through
    // CoreText by name. CPUI maps SF Pro to the system face in that case.
    DesktopFont {
        family: family
            .filter(|name| !name.starts_with('.'))
            .unwrap_or_default(),
        size: Some(size as f32),
        weight: None,
    }
}

#[cfg(windows)]
fn message_font() -> Option<DesktopFont> {
    use windows_sys::Win32::UI::{
        HiDpi::GetDpiForSystem,
        WindowsAndMessaging::{NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS, SystemParametersInfoW},
    };
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    // SAFETY: GETNONCLIENTMETRICS writes the supplied structure synchronously.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            (&raw mut metrics).cast(),
            0,
        )
    };
    if ok == 0 {
        return None;
    }
    let font = metrics.lfMessageFont;
    let name = &font.lfFaceName;
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    // SAFETY: GetDpiForSystem has no preconditions. Negative lfHeight is
    // character height in device pixels; don't scale it twice on HiDPI.
    let dpi = unsafe { GetDpiForSystem() };
    Some(DesktopFont {
        family: String::from_utf16(&name[..end]).ok()?,
        size: (font.lfHeight < 0 && dpi != 0)
            .then(|| font.lfHeight.unsigned_abs() as f32 * 96. / dpi as f32),
        weight: font.lfWeight.try_into().ok(),
    })
}
