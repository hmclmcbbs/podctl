//! Fonts the bubble draws with.

use std::sync::OnceLock;

/// Bundled Latin font: the fallback when the system has no CJK face.
pub static UI_FONT: &[u8] = include_bytes!("../../../assets/fonts/NotoSans-Regular.ttf");

struct Resolved {
    data: &'static [u8],
    index: u32,
}

static FONT: OnceLock<Resolved> = OnceLock::new();

/// Where a Simplified-Chinese face usually lives. Noto's `.ttc` holds
/// JP/KR/SC/TC/HK at 0..4, so the collection index matters.
const CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/arphic/uming.ttc",
];

/// The CJK font if one exists, ready to parse.
pub fn ui_font() -> (&'static [u8], u32) {
    let r = FONT.get_or_init(|| {
        resolve().unwrap_or(Resolved {
            data: UI_FONT,
            index: 0,
        })
    });
    (r.data, r.index)
}

fn resolve() -> Option<Resolved> {
    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        let mut index = 0u32;
        for i in 0..8u32 {
            match ttf_parser::Face::parse(data, i) {
                Ok(f) => {
                    let family = f
                        .names()
                        .into_iter()
                        .filter(|n| n.name_id == ttf_parser::name_id::FAMILY)
                        .find_map(|n| n.to_string());
                    if let Some(name) = family
                        && (name.contains(" SC") || name.contains("CN"))
                    {
                        index = i;
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // It has to actually carry Han glyphs.
        if let Ok(f) = ttf_parser::Face::parse(data, index)
            && f.glyph_index('中').is_some()
        {
            return Some(Resolved { data, index });
        }
    }
    None
}
