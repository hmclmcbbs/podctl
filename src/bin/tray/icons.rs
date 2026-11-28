//! The tray's own icons: the pair of buds over a level bar, written out
//! at startup and handed to the host through `IconThemePath`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The levels there is an icon for; a reading shows as the nearest.
const STEPS: [u8; 6] = [10, 20, 40, 60, 80, 100];
/// At or below this the bar turns red.
const RED_UP_TO: u8 = 20;

const INDEX: &str = "\
[Icon Theme]
Name=Hicolor
Directories=scalable/status

[scalable/status]
Size=16
MinSize=8
MaxSize=512
Type=Scalable
Context=Status
";

/// How the pair and the bar are drawn on the 16 px grid.
struct Shape {
    head_r: f64,
    head_y: f64,
    /// Centre of each head, and the left edge of its stem.
    buds: [(f64, f64); 2],
    stem_w: f64,
    stem_h: f64,
    bar_x: f64,
    bar_y: f64,
    bar_w: f64,
    bar_h: f64,
    /// The bar while charging, shortened to make room for the bolt.
    bar_w_charging: f64,
    /// Heads and stems as shapes of their own. In one path their
    /// opposite windings cut a hole where they overlap.
    solid: bool,
}

/// For panels that draw the icon at 22 px and up, like Plasma's.
const FINE: Shape = Shape {
    head_r: 2.9,
    head_y: 3.6,
    buds: [(4.2, 5.0), (11.8, 9.0)],
    stem_w: 2.0,
    stem_h: 7.4,
    bar_x: 1.0,
    bar_y: 12.5,
    bar_w: 14.0,
    bar_h: 3.0,
    bar_w_charging: 10.5,
    solid: false,
};

/// GNOME draws every tray icon at 16 px next to its solid system icons,
/// where the fine lines all but vanish.
const BOLD: Shape = Shape {
    head_r: 3.4,
    head_y: 3.9,
    buds: [(4.0, 4.6), (12.0, 8.6)],
    stem_w: 2.8,
    stem_h: 7.3,
    bar_x: 0.5,
    bar_y: 12.0,
    bar_w: 15.0,
    bar_h: 4.0,
    bar_w_charging: 11.0,
    solid: true,
};

pub const PLAIN: &str = "podctl-airpods-symbolic";
pub const DISCONNECTED: &str = "podctl-airpods-disconnected-symbolic";

static THEME: OnceLock<PathBuf> = OnceLock::new();

/// Where the icons went, once [`setup`] managed to write them.
pub fn theme_path() -> Option<&'static Path> {
    THEME.get().map(PathBuf::as_path)
}

/// Write the icons for this session. systemd hands the unit its own
/// runtime directory; started by hand, the tray makes one.
pub fn setup() -> std::io::Result<()> {
    let dir = match std::env::var_os("RUNTIME_DIRECTORY") {
        Some(d) => PathBuf::from(d),
        None => podctl::xdg::runtime_home()
            .ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is not set"))?
            .join("podctl-tray"),
    };
    let shape = if podctl::xdg::on_gnome() {
        &BOLD
    } else {
        &FINE
    };
    let path = install(&dir, shape)?;
    let _ = THEME.set(path);
    Ok(())
}

pub fn level(pct: u8, charging: bool) -> String {
    let step = STEPS
        .into_iter()
        .min_by_key(|&s| s.abs_diff(pct))
        .unwrap_or(100);
    if charging {
        format!("podctl-airpods-{step}-charging-symbolic")
    } else {
        format!("podctl-airpods-{step}-symbolic")
    }
}

/// Write every icon below `dir` and return the path for
/// `IconThemePath`. Hosts look the names up in a `hicolor` theme there.
fn install(dir: &Path, shape: &Shape) -> std::io::Result<PathBuf> {
    let status = dir.join("hicolor/scalable/status");
    std::fs::create_dir_all(&status)?;
    // GTK and St only look into directories a theme index names; Plasma
    // finds the files without it.
    std::fs::write(dir.join("hicolor/index.theme"), INDEX)?;
    let mut all = vec![
        (PLAIN.to_string(), svg(shape, None, false, false)),
        (DISCONNECTED.to_string(), svg(shape, None, false, true)),
    ];
    for step in STEPS {
        for charging in [false, true] {
            all.push((
                level(step, charging),
                svg(shape, Some(step), charging, false),
            ));
        }
    }
    for (name, body) in all {
        std::fs::write(status.join(format!("{name}.svg")), body)?;
    }
    Ok(dir.to_path_buf())
}

fn svg(s: &Shape, level: Option<u8>, charging: bool, faded: bool) -> String {
    let mut buds = Vec::new();
    for (cx, sx) in s.buds {
        buds.push(circle(cx, s.head_y, s.head_r));
        buds.push(rounded(sx, s.head_y, s.stem_w, s.stem_h, s.stem_w / 2.0));
    }
    let mut paths = if s.solid {
        buds.iter()
            .map(|d| path("ColorScheme-Text", d, None))
            .collect()
    } else {
        vec![path("ColorScheme-Text", &buds.concat(), None)]
    };
    if level.is_some() || faded {
        // Charging shortens the bar to make room for the bolt beside it.
        let width = if charging { s.bar_w_charging } else { s.bar_w };
        let bar = |w: f64| rounded(s.bar_x, s.bar_y, w, s.bar_h, s.bar_h / 2.0);
        paths.push(path("ColorScheme-Text", &bar(width), Some(0.3)));
        if let Some(pct) = level {
            let class = if pct <= RED_UP_TO && !charging {
                "ColorScheme-NegativeText error"
            } else {
                "ColorScheme-PositiveText success"
            };
            paths.push(path(class, &bar(width * f64::from(pct) / 100.0), None));
        }
        if charging {
            paths.push(path(
                "ColorScheme-Text",
                "M14.8 11.2L12.3 14.1H13.7L13.1 16L15.6 12.9H14.2Z",
                None,
            ));
        }
    }
    let opacity = if faded { r#" opacity="0.45""# } else { "" };
    format!(
        concat!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16">"#,
            r#"<style id="current-color-scheme" type="text/css">"#,
            ".ColorScheme-Text{{color:#232629}}.ColorScheme-PositiveText{{color:#27ae60}}",
            ".ColorScheme-NegativeText{{color:#da4453}}</style>",
            "<g{}>{}</g></svg>\n"
        ),
        opacity,
        paths.concat()
    )
}

fn path(class: &str, d: &str, opacity: Option<f64>) -> String {
    let opacity = opacity
        .map(|o| format!(r#" opacity="{o}""#))
        .unwrap_or_default();
    format!(r#"<path class="{class}" fill="currentColor"{opacity} d="{d}"/>"#)
}

fn circle(cx: f64, cy: f64, r: f64) -> String {
    let arc = format!("A{} {} 0 1 0", n(r), n(r));
    format!(
        "M{} {cy}{arc} {} {cy}{arc} {} {cy}Z",
        n(cx - r),
        n(cx + r),
        n(cx - r),
        cy = n(cy)
    )
}

fn rounded(x: f64, y: f64, w: f64, h: f64, r: f64) -> String {
    let r = r.min(w / 2.0).min(h / 2.0);
    let arc = format!("A{} {} 0 0 1", n(r), n(r));
    let (l, t, right, bottom) = (n(x + r), n(y + r), n(x + w - r), n(y + h - r));
    format!(
        "M{l} {}H{right}{arc} {} {t}V{bottom}{arc} {right} {}H{l}{arc} {} {bottom}V{t}{arc} {l} {}Z",
        n(y),
        n(x + w),
        n(y + h),
        n(x),
        n(y),
    )
}

/// A coordinate with at most two decimals, and none it does not need.
fn n(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bold_heads_are_shapes_of_their_own() {
        let body = svg(&BOLD, Some(100), false, false);
        // Two heads, two stems, the bar's track and its fill.
        assert_eq!(body.matches("<path").count(), 6, "{body}");
        assert_eq!(
            svg(&FINE, Some(100), false, false).matches("<path").count(),
            3
        );
    }

    #[test]
    fn a_reading_shows_as_the_nearest_step() {
        assert_eq!(level(3, false), "podctl-airpods-10-symbolic");
        assert_eq!(level(31, false), "podctl-airpods-40-symbolic");
        assert_eq!(level(95, true), "podctl-airpods-100-charging-symbolic");
    }

    #[test]
    fn every_name_handed_out_is_written() {
        for (i, shape) in [&FINE, &BOLD].into_iter().enumerate() {
            let dir = std::env::temp_dir().join(format!("podctl-icons-{}-{i}", std::process::id()));
            install(&dir, shape).unwrap();
            check_written(&dir);
        }
    }

    fn check_written(dir: &Path) {
        assert!(
            std::fs::read_to_string(dir.join("hicolor/index.theme"))
                .unwrap()
                .contains("scalable/status")
        );
        let status = dir.join("hicolor/scalable/status");
        for name in STEPS
            .iter()
            .flat_map(|&s| [level(s, false), level(s, true)])
            .chain([PLAIN.into(), DISCONNECTED.into()])
        {
            let body = std::fs::read_to_string(status.join(format!("{name}.svg"))).unwrap();
            assert!(body.starts_with("<svg") && body.contains("ColorScheme-Text"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// 托盘图标要表达的状态。`TrayState::icon_name` 与 `pixmaps` 都用它，
/// 保证「图标名」和「像素图」永远是同一个状态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconSpec {
    /// 没连上 / 守护进程不在。
    Disconnected,
    /// 连上了但电量还没读到。
    Plain,
    /// 电量最低的那只耳机的百分比（以及是否都在充电）。
    Level { pct: u8, charging: bool },
}

impl IconSpec {
    /// 该状态对应的图标名（供支持 `IconThemePath` 的宿主用）。
    pub fn icon_name(self) -> String {
        match self {
            Self::Disconnected => DISCONNECTED.to_string(),
            Self::Plain => PLAIN.to_string(),
            Self::Level { pct, charging } => level(pct, charging),
        }
    }
}

/// 现行的图形（GNOME 面板更小，用粗一点的形状）。
fn current_shape() -> &'static Shape {
    if podctl::xdg::on_gnome() {
        &BOLD
    } else {
        &FINE
    }
}

/// 直接给出像素图（ARGB32，网络字节序）。
///
/// 有些宿主（inir/quickshell 就是）不看 `IconThemePath`，于是自定义图标名
/// 全查不到 —— 图标空白、连托盘项都点不出来。把图标位图一并发布出去，
/// 谁都能显示。
#[must_use]
pub fn pixmaps(spec: IconSpec) -> Vec<(i32, i32, Vec<u8>)> {
    const SIZES: [u32; 4] = [16, 22, 32, 48];
    let shape = current_shape();
    SIZES
        .iter()
        .map(|&size| (size as i32, size as i32, rasterize(shape, spec, size)))
        .collect()
}

/// 和 `svg()` 同一套几何，直接用 tiny-skia 画出来。
fn rasterize(shape: &Shape, spec: IconSpec, size: u32) -> Vec<u8> {
    use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Transform};

    const TEXT: (u8, u8, u8) = (0x23, 0x26, 0x29);
    const POSITIVE: (u8, u8, u8) = (0x27, 0xae, 0x60);
    const NEGATIVE: (u8, u8, u8) = (0xda, 0x44, 0x53);

    let faded = matches!(spec, IconSpec::Disconnected);
    let base_alpha = if faded { 0.45_f32 } else { 1.0 };
    let mut pixmap = Pixmap::new(size, size).expect("non-zero icon size");
    let scale = size as f32 / 16.0;
    let transform = Transform::from_scale(scale, scale);
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };

    // 耳机本体：两个耳罩 + 两根柄。
    let mut body = PathBuilder::new();
    for (cx, sx) in shape.buds {
        body.push_circle(cx as f32, shape.head_y as f32, shape.head_r as f32);
        push_stadium(&mut body, sx, shape.head_y, shape.stem_w, shape.stem_h);
    }
    if let Some(path) = body.finish() {
        paint.set_color(argb(TEXT, base_alpha));
        pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
    }

    let (level, charging) = match spec {
        IconSpec::Level { pct, charging } => (Some(pct), charging),
        _ => (None, false),
    };
    if level.is_some() || faded {
        // 充电时电量条缩短，给闪电让位。
        let width = if charging {
            shape.bar_w_charging
        } else {
            shape.bar_w
        };
        let mut track = PathBuilder::new();
        push_stadium(&mut track, shape.bar_x, shape.bar_y, width, shape.bar_h);
        if let Some(path) = track.finish() {
            paint.set_color(argb(TEXT, 0.3 * base_alpha));
            pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
        }
        if let Some(pct) = level {
            let filled = width * f64::from(pct) / 100.0;
            if filled > 0.0 {
                let mut bar = PathBuilder::new();
                push_stadium(&mut bar, shape.bar_x, shape.bar_y, filled, shape.bar_h);
                if let Some(path) = bar.finish() {
                    let color = if pct <= RED_UP_TO && !charging {
                        NEGATIVE
                    } else {
                        POSITIVE
                    };
                    paint.set_color(argb(color, base_alpha));
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
                }
            }
        }
        if charging {
            // 与 SVG 里同一个闪电多边形。
            let mut bolt = PathBuilder::new();
            bolt.move_to(14.8, 11.2);
            bolt.line_to(12.3, 14.1);
            bolt.line_to(13.7, 14.1);
            bolt.line_to(13.1, 16.0);
            bolt.line_to(15.6, 12.9);
            bolt.line_to(14.2, 12.9);
            bolt.close();
            if let Some(path) = bolt.finish() {
                paint.set_color(argb(TEXT, base_alpha));
                pixmap.fill_path(&path, &paint, FillRule::Winding, transform, None);
            }
        }
    }

    // pixmap 里是预乘的 RGBA；SNI 要 ARGB32（网络字节序），先反预乘。
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for px in pixmap.data().as_chunks::<4>().0 {
        let a = u32::from(px[3]);
        let unpremultiply = |c: u8| (u32::from(c) * 255).checked_div(a).unwrap_or(0).min(255);
        let (r, g, b) = (
            unpremultiply(px[0]),
            unpremultiply(px[1]),
            unpremultiply(px[2]),
        );
        out.push(a as u8);
        out.push(r as u8);
        out.push(g as u8);
        out.push(b as u8);
    }
    out
}

fn argb((r, g, b): (u8, u8, u8), alpha: f32) -> tiny_skia::Color {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    tiny_skia::Color::from_rgba8(r, g, b, a)
}

/// 圆角条：两端各一个圆，中间一块矩形（nonzero 填充天然并集）。
fn push_stadium(pb: &mut tiny_skia::PathBuilder, x: f64, y: f64, w: f64, h: f64) {
    use tiny_skia::Rect;
    let r = (w / 2.0).min(h / 2.0);
    if w >= h {
        pb.push_circle((x + r) as f32, (y + h / 2.0) as f32, r as f32);
        pb.push_circle((x + w - r) as f32, (y + h / 2.0) as f32, r as f32);
        if let Some(rect) = Rect::from_xywh(
            x as f32,
            (y + h / 2.0 - r) as f32,
            w as f32,
            (2.0 * r) as f32,
        ) {
            pb.push_rect(rect);
        }
    } else {
        pb.push_circle((x + w / 2.0) as f32, (y + r) as f32, r as f32);
        pb.push_circle((x + w / 2.0) as f32, (y + h - r) as f32, r as f32);
        if let Some(rect) = Rect::from_xywh(
            (x + w / 2.0 - r) as f32,
            y as f32,
            (2.0 * r) as f32,
            h as f32,
        ) {
            pb.push_rect(rect);
        }
    }
}

#[cfg(test)]
mod pixmap_tests {
    use super::{IconSpec, pixmaps};

    #[test]
    fn pixmaps_are_argb32_and_not_blank() {
        for spec in [
            IconSpec::Disconnected,
            IconSpec::Plain,
            IconSpec::Level {
                pct: 80,
                charging: false,
            },
            IconSpec::Level {
                pct: 10,
                charging: true,
            },
        ] {
            let list = pixmaps(spec);
            assert_eq!(list.len(), 4, "16/22/32/48 四档");
            for (w, h, data) in list {
                assert_eq!(data.len(), (w * h * 4) as usize, "{spec:?} {w}x{h}");
                let opaque = data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0] > 0)
                    .count();
                assert!(
                    opaque > 20,
                    "{spec:?} 画出来不能是空白 (只有 {opaque} 个不透明像素)"
                );
            }
        }
    }

    #[test]
    fn a_level_draws_a_longer_bar_than_a_low_one() {
        // 数"绿色"像素: 电量条的外框是 30% 灰, 填充才是绿/红,
        // 所以满电的绿色像素一定比 10% 的多。
        let filled = |spec| {
            pixmaps(spec)
                .into_iter()
                .next()
                .map(|(_, _, data)| {
                    // ARGB32: [A, R, G, B] —— G 比 R/B 都大就是绿色
                    data.as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[2] > px[1] && px[2] > px[3] && px[0] > 0)
                        .count()
                })
                .unwrap_or(0)
        };
        let low = filled(IconSpec::Level {
            pct: 40,
            charging: false,
        });
        let high = filled(IconSpec::Level {
            pct: 100,
            charging: false,
        });
        assert!(low > 0, "40% 也要画出一段电量条");
        assert!(high > low, "满电的图标电量条更长: {high} vs {low}");
    }
}
