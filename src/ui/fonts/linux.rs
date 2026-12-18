use super::{DesktopFont, FontSet, FontSpec};
use fontconfig::{FC_FAMILY, Fontconfig, Pattern};
use std::{env, ffi::CString, path::Path, process::Command};

mod xsettings;

pub(super) fn fallbacks(fonts: &mut FontSet) {
    // Match by family so the renderer selects the right face in TTC files.
    // Opening the same path at index zero often selects Japanese glyphs.
    fonts.ui.push(FontSpec::Name("sans-serif".into()));
    if let Some(fallback) = chinese_fallback() {
        fonts.ui.push(FontSpec::Name(fallback.into()));
    }
}
fn chinese_fallback() -> Option<&'static str> {
    // A language-tagged fontconfig query can still return the wrong regional
    // face. Match installed family names for the active interface language.
    let fc = Fontconfig::new()?;
    let candidates: &[&str] = match crate::i18n::current() {
        crate::i18n::Resolved::ZhTw => &[
            "Noto Sans CJK TC",
            "Source Han Sans TC",
            "Source Han Sans TW",
            "Sarasa Gothic TC",
            "Noto Sans CJK SC",
        ],
        crate::i18n::Resolved::Ja => &[
            "Noto Sans CJK JP",
            "Source Han Sans JP",
            "Source Han Sans",
            "Sarasa Gothic J",
            "IPAexGothic",
        ],
        _ => &[
            "Noto Sans CJK SC",
            "Source Han Sans SC",
            "Source Han Sans CN",
            "Sarasa Gothic SC",
            "WenQuanYi Micro Hei",
        ],
    };
    candidates.iter().copied().find(|name| {
        let Ok(mut query) = Pattern::new(&fc) else {
            return false;
        };
        let family = CString::new(*name).unwrap();
        query.add_string(FC_FAMILY, &family).is_ok()
            && query.font_match().is_ok_and(|matched| {
                matched
                    .get_string(FC_FAMILY)
                    .is_ok_and(|found| found == *name)
            })
    })
}

pub(super) fn desktop_font() -> Option<DesktopFont> {
    let desktop = env::var("XDG_CURRENT_DESKTOP")
        .or_else(|_| env::var("XDG_SESSION_DESKTOP"))
        .unwrap_or_default();
    let dir = directories::BaseDirs::new()?;
    let dir = dir.config_dir();
    let is = |name: &str| desktop.split(':').any(|s| s.eq_ignore_ascii_case(name));
    if (is("KDE") || is("Plasma") || desktop.is_empty())
        && let Some(font) = qt_font(dir, "kdeglobals", "General")
    {
        return Some(font);
    }
    if is("LXQt")
        && let Some(font) = qt_font(dir, "lxqt/lxqt.conf", "Qt")
    {
        return Some(font);
    }
    // GTK settings daemons (including Xfce, MATE and standalone XSettings
    // managers) expose the effective value, including per-session overrides.
    if env::var_os("WAYLAND_DISPLAY").is_none()
        && let Some(font) = xsettings::font()
    {
        return Some(font);
    }
    let schema = if is("MATE") {
        Some("org.mate.interface")
    } else if is("X-Cinnamon") || is("Cinnamon") {
        Some("org.cinnamon.desktop.interface")
    } else if is("GNOME") || is("Unity") || is("Budgie") || is("Pantheon") {
        Some("org.gnome.desktop.interface")
    } else {
        None
    };
    if let Some(font) = schema.and_then(gsettings_font) {
        return Some(font);
    }
    if is("XFCE")
        && let Some(font) = xfce_font(dir)
    {
        return Some(font);
    }
    gtk_config(dir)
}

fn xfce_font(dir: &Path) -> Option<DesktopFont> {
    let xml = crate::safety::read_to_string_limited(
        &dir.join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml"),
        1024 * 1024,
    )
    .ok()?;
    let doc = roxmltree::Document::parse(&xml).ok()?;
    let gtk = doc
        .descendants()
        .find(|n| n.attribute("name") == Some("Gtk"))?;
    let value = gtk
        .children()
        .find(|n| n.attribute("name") == Some("FontName"))?
        .attribute("value")?;
    gtk_font(value)
}

fn gtk_config(dir: &Path) -> Option<DesktopFont> {
    ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"]
        .iter()
        .find_map(|file| {
            let config =
                crate::safety::read_to_string_limited(&dir.join(file), 1024 * 1024).ok()?;
            gtk_font(setting(&config, "Settings", "gtk-font-name")?)
        })
}

fn qt_font(dir: &Path, file: &str, section: &str) -> Option<DesktopFont> {
    let config = crate::safety::read_to_string_limited(&dir.join(file), 1024 * 1024).ok()?;
    let description = setting(&config, section, "font")?.trim_matches('"');
    let mut fields = description.split(',').map(str::trim);
    let family = fields.next()?.to_owned();
    if family.is_empty() {
        return None;
    }
    let pt = fields.next().and_then(|s| s.parse::<f32>().ok());
    let px = fields.next().and_then(|s| s.parse::<f32>().ok());
    // Qt 5 uses a 0..99 weight scale, Qt 6 stores CSS weights.
    let weight = fields
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .map(|v| match v {
            0..=11 => 100,
            12..=24 => 200,
            25..=49 => 300,
            50..=56 => 400,
            57..=62 => 500,
            63..=74 => 600,
            75..=80 => 700,
            81..=86 => 800,
            87..=99 => 900,
            _ => v,
        });
    Some(DesktopFont {
        family,
        size: pt.filter(|v| *v > 0.).map(points).or(px),
        weight,
    })
}

fn points(pt: f32) -> f32 {
    pt * 96. / 72.
}

fn gsettings_font(schema: &str) -> Option<DesktopFont> {
    let mut cmd = Command::new("gsettings");
    crate::safety::scrub_sfs_env(&mut cmd);
    let out = cmd.args(["get", schema, "font-name"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    gtk_font(
        std::str::from_utf8(&out.stdout)
            .ok()?
            .trim()
            .trim_matches('\''),
    )
}

fn gtk_font(value: &str) -> Option<DesktopFont> {
    let mut family = value.trim().trim_matches('"');
    let mut size = None;
    if let Some((name, number)) = family.rsplit_once(char::is_whitespace)
        && let Ok(n) = number.trim_end_matches("px").parse::<f32>()
    {
        family = name.trim_end();
        size = Some(if number.ends_with("px") { n } else { points(n) });
    }
    let mut weight = None;
    if let Some((name, style)) = family.rsplit_once(char::is_whitespace) {
        weight = match style.to_ascii_lowercase().as_str() {
            "light" => Some(300),
            "regular" | "normal" => Some(400),
            "medium" => Some(500),
            "semibold" | "demibold" => Some(600),
            "bold" => Some(700),
            "black" => Some(900),
            _ => None,
        };
        if weight.is_some() {
            family = name;
        }
    }
    let family = family.trim_end_matches(',').trim();
    (!family.is_empty()).then(|| DesktopFont {
        family: family.to_owned(),
        size,
        weight,
    })
}
fn setting<'a>(config: &'a str, section: &str, key: &str) -> Option<&'a str> {
    let mut active = false;
    for line in config.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            active = name == section;
        } else if active
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn qt_selects_general_font_and_understands_qt5_and_qt6_weights() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("kdeglobals"),
            "[Other]\nfont=Ignored\n[General]\nfont=更纱黑体 SC,10,-1,5,400,0,0,0,0\n",
        )
        .unwrap();
        let kde = qt_font(dir.path(), "kdeglobals", "General").unwrap();
        assert_eq!(kde.family, "更纱黑体 SC");
        assert_eq!(kde.size, Some(40. / 3.));
        assert_eq!(kde.weight, Some(400));
        fs::write(
            dir.path().join("lxqt.conf"),
            "[Qt]\nfont=\"Example UI,-1,15,5,50,0\"",
        )
        .unwrap();
        let lxqt = qt_font(dir.path(), "lxqt.conf", "Qt").unwrap();
        assert_eq!(lxqt.family, "Example UI");
        assert_eq!(lxqt.size, Some(15.));
        assert_eq!(lxqt.weight, Some(400));
    }

    #[test]
    fn gtk_preserves_regional_suffixes_and_converts_units_once() {
        assert_eq!(gtk_font("更纱黑体 SC,  10").unwrap().family, "更纱黑体 SC");
        assert_eq!(
            gtk_font("Noto Sans CJK SC").unwrap().family,
            "Noto Sans CJK SC"
        );
        assert_eq!(
            gtk_font("Source Han Sans SC Medium 10.5"),
            Some(DesktopFont {
                family: "Source Han Sans SC".into(),
                weight: Some(500),
                size: Some(14.)
            })
        );
        assert_eq!(gtk_font("Sans 16px").unwrap().size, Some(16.));
        assert!(gtk_font("").is_none());
    }

    #[test]
    fn xfce_and_gtk_read_their_own_scoped_preferences() {
        let root = tempfile::tempdir().unwrap();
        let xfce = root.path().join("xfce4/xfconf/xfce-perchannel-xml");
        fs::create_dir_all(&xfce).unwrap();
        fs::write(xfce.join("xsettings.xml"),r#"<channel><property name="Gtk"><property name="FontName" type="string" value="Example SC 12"/></property></channel>"#).unwrap();
        assert_eq!(xfce_font(root.path()).unwrap().family, "Example SC");
        let gtk = root.path().join("gtk-3.0");
        fs::create_dir(&gtk).unwrap();
        fs::write(
            gtk.join("settings.ini"),
            "[Settings]\ngtk-font-name = Example UI 11",
        )
        .unwrap();
        assert_eq!(gtk_config(root.path()).unwrap().family, "Example UI");
    }
}
