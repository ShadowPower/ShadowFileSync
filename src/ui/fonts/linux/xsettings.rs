use super::{DesktopFont, gtk_font};
use x11rb::{NONE, protocol::xproto::ConnectionExt};

pub(super) fn font() -> Option<DesktopFont> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let atom = |name: &[u8]| Some(conn.intern_atom(true, name).ok()?.reply().ok()?.atom);
    let selection = atom(format!("_XSETTINGS_S{screen}").as_bytes())?;
    if selection == NONE {
        return None;
    }
    let owner = conn
        .get_selection_owner(selection)
        .ok()?
        .reply()
        .ok()?
        .owner;
    if owner == NONE {
        return None;
    }
    let settings = atom(b"_XSETTINGS_SETTINGS")?;
    let reply = conn
        .get_property(false, owner, settings, settings, 0, 65536)
        .ok()?
        .reply()
        .ok()?;
    gtk_font(description(&reply.value)?)
}

// XSETTINGS 0.5 uses the owner's byte order and 4-byte aligned strings.
fn description(mut bytes: &[u8]) -> Option<&str> {
    let order = *bytes.first()?;
    let number = |b: &[u8]| {
        let append = |v: u32, &n: &u8| (v << 8) | u32::from(n);
        match order {
            0 => Some(b.iter().rev().fold(0, append)),
            1 => Some(b.iter().fold(0, append)),
            _ => None,
        }
    };
    let count = number(bytes.get(8..12)?)?;
    bytes = &bytes[12..];
    for _ in 0..count {
        let kind = *bytes.first()?;
        let len = number(bytes.get(2..4)?)? as usize;
        let name = bytes.get(4..4 + len)?;
        bytes = bytes.get(8 + len.next_multiple_of(4)..)?;
        bytes = match kind {
            0 => bytes.get(4..)?,
            1 => {
                let len = number(bytes.get(..4)?)? as usize;
                let string = bytes.get(4..)?.get(..len)?;
                if name == b"Gtk/FontName" {
                    return std::str::from_utf8(string).ok();
                }
                bytes.get(4 + len.next_multiple_of(4)..)?
            }
            2 => bytes.get(8..)?,
            _ => return None,
        };
    }
    None
}

#[test]
fn reads_both_byte_orders_and_rejects_incomplete_properties() {
    for big in [false, true] {
        let u32_bytes = |n: u32| {
            if big {
                n.to_be_bytes()
            } else {
                n.to_le_bytes()
            }
        };
        let u16_bytes = |n: u16| {
            if big {
                n.to_be_bytes()
            } else {
                n.to_le_bytes()
            }
        };
        let mut data = vec![0; 8];
        data[0] = u8::from(big);
        data.extend(u32_bytes(2));
        data.extend([0, 0]);
        data.extend(u16_bytes(3));
        data.extend(b"Dpi\0");
        data.extend([0; 8]);
        data.extend([1, 0]);
        data.extend(u16_bytes(12));
        data.extend(b"Gtk/FontName");
        data.extend([0; 4]);
        data.extend(u32_bytes(9));
        data.extend(b"Noto SC 9");
        assert_eq!(description(&data), Some("Noto SC 9"));
        for len in 0..data.len() {
            assert_eq!(description(&data[..len]), None);
        }
    }
}
