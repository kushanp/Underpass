//! Lucide 0.468.0 outlines translated from the upstream 24 × 24 SVGs.
//! See THIRD-PARTY-LICENSES.txt for attribution.

use windows::Win32::Foundation::{COLORREF, POINT};
use windows::Win32::Graphics::Gdi::*;

use Path::{Close, Curve, Line, Move};

#[derive(Clone, Copy)]
pub(crate) struct Icon(&'static [Path]);

enum Path {
    Move(f32, f32),
    Line(f32, f32),
    Curve((f32, f32), (f32, f32), (f32, f32)),
    Close,
    Circle(i32, i32, i32),
    RoundRect(i32, i32, i32, i32),
}

pub(crate) const PLUS: Icon = Icon(&[Move(5., 12.), Line(19., 12.), Move(12., 5.), Line(12., 19.)]);

pub(crate) const LINK_2: Icon = Icon(&[
    Move(9., 17.),
    Line(7., 17.),
    Curve((4.239, 17.), (2., 14.761), (2., 12.)),
    Curve((2., 9.239), (4.239, 7.), (7., 7.)),
    Line(9., 7.),
    Move(15., 7.),
    Line(17., 7.),
    Curve((19.761, 7.), (22., 9.239), (22., 12.)),
    Curve((22., 14.761), (19.761, 17.), (17., 17.)),
    Line(15., 17.),
    Move(8., 12.),
    Line(16., 12.),
]);

pub(crate) const PLAY: Icon = Icon(&[Move(6., 3.), Line(20., 12.), Line(6., 21.), Close]);
pub(crate) const PAUSE: Icon = Icon(&[
    Path::RoundRect(14, 4, 18, 20),
    Path::RoundRect(6, 4, 10, 20),
]);

pub(crate) const CHECK_CHECK: Icon = Icon(&[
    Move(18., 6.),
    Line(7., 17.),
    Line(2., 12.),
    Move(22., 10.),
    Line(14.5, 17.5),
    Line(13., 16.),
]);

pub(crate) const LIST_MINUS: Icon = Icon(&[
    Move(3., 5.), Line(4., 5.), Move(8., 5.), Line(21., 5.),
    Move(3., 12.), Line(4., 12.), Move(8., 12.), Line(21., 12.),
    Move(3., 19.), Line(4., 19.), Move(8., 19.), Line(11., 19.),
    Move(15., 19.), Line(22., 19.),
]);

pub(crate) const CHART_NO_AXES_COLUMN: Icon = Icon(&[
    Move(18., 20.),
    Line(18., 10.),
    Move(12., 20.),
    Line(12., 4.),
    Move(6., 20.),
    Line(6., 14.),
]);

pub(crate) const LIST_TREE: Icon = Icon(&[
    Move(21., 12.),
    Line(13., 12.),
    Move(21., 6.),
    Line(8., 6.),
    Move(21., 18.),
    Line(13., 18.),
    Move(3., 6.),
    Line(3., 10.),
    Curve((3., 11.1), (3.9, 12.), (5., 12.)),
    Line(8., 12.),
    Move(3., 10.),
    Line(3., 16.),
    Curve((3., 17.1), (3.9, 18.), (5., 18.)),
    Line(8., 18.),
]);

pub(crate) const USERS: Icon = Icon(&[
    Move(16., 21.),
    Line(16., 19.),
    Curve((16., 16.791), (14.209, 15.), (12., 15.)),
    Line(6., 15.),
    Curve((3.791, 15.), (2., 16.791), (2., 19.)),
    Line(2., 21.),
    Path::Circle(9, 7, 4),
    Move(22., 21.),
    Line(22., 19.),
    Curve((22., 17.177), (20.766, 15.586), (19., 15.13)),
    Move(16., 3.13),
    Curve((18.14, 3.678), (19.431, 5.857), (18.883, 7.997)),
    Curve((18.521, 9.412), (17.415, 10.517), (16., 10.88)),
]);

pub(crate) const RADIO: Icon = Icon(&[
    Move(4.9, 19.1),
    Curve((1., 15.2), (1., 8.8), (4.9, 4.9)),
    Move(7.8, 16.2),
    Curve((5.5, 13.9), (5.5, 10.1), (7.8, 7.7)),
    Path::Circle(12, 12, 2),
    Move(16.2, 7.8),
    Curve((18.5, 10.1), (18.5, 13.9), (16.2, 16.3)),
    Move(19.1, 4.9),
    Curve((23., 8.8), (23., 15.1), (19.1, 19.)),
]);

pub(crate) const CHEVRON_RIGHT: Icon = Icon(&[Move(9., 18.), Line(15., 12.), Line(9., 6.)]);
pub(crate) const CHEVRON_DOWN: Icon = Icon(&[Move(6., 9.), Line(12., 15.), Line(18., 9.)]);
pub(crate) const CHEVRON_UP: Icon = Icon(&[Move(18., 15.), Line(12., 9.), Line(6., 15.)]);

pub(crate) const FILE: Icon = Icon(&[
    Move(14.5, 2.),
    Line(6., 2.),
    Curve((4.895, 2.), (4., 2.895), (4., 4.)),
    Line(4., 20.),
    Curve((4., 21.105), (4.895, 22.), (6., 22.)),
    Line(18., 22.),
    Curve((19.105, 22.), (20., 21.105), (20., 20.)),
    Line(20., 7.5),
    Close,
    Move(14., 2.),
    Line(14., 6.),
    Curve((14., 7.105), (14.895, 8.), (16., 8.)),
    Line(20., 8.),
]);

pub(crate) const CHECK: Icon = Icon(&[Move(20., 6.), Line(9., 17.), Line(4., 12.)]);
pub(crate) const X: Icon = Icon(&[Move(18., 6.), Line(6., 18.), Move(6., 6.), Line(18., 18.)]);

pub(crate) const PLUG: Icon = Icon(&[
    Move(12., 22.),
    Line(12., 17.),
    Move(9., 8.),
    Line(9., 3.),
    Move(15., 8.),
    Line(15., 3.),
    Move(18., 8.),
    Line(18., 13.),
    Curve((18., 15.209), (16.209, 17.), (14., 17.)),
    Line(10., 17.),
    Curve((7.791, 17.), (6., 15.209), (6., 13.)),
    Line(6., 8.),
    Move(5., 8.),
    Line(19., 8.),
]);

pub(crate) const FOLDER_OPEN: Icon = Icon(&[
    Move(6., 14.),
    Line(7.5, 11.1),
    Curve((7.84, 10.43), (8.5, 10.), (9.24, 10.)),
    Line(20., 10.),
    Curve((21.3, 10.), (22.26, 11.24), (21.94, 12.5)),
    Line(20.4, 18.5),
    Curve((20.17, 19.38), (19.37, 20.), (18.46, 20.)),
    Line(4., 20.),
    Curve((2.895, 20.), (2., 19.105), (2., 18.)),
    Line(2., 6.),
    Curve((2., 4.895), (2.895, 4.), (4., 4.)),
    Line(7.9, 4.),
    Curve((8.58, 4.), (9.22, 4.34), (9.59, 4.9)),
    Line(10.4, 6.1),
    Curve((10.77, 6.66), (11.41, 7.), (12.1, 7.)),
    Line(18., 7.),
    Curve((19.105, 7.), (20., 7.895), (20., 9.)),
    Line(20., 10.),
]);

/// Stroke a Lucide outline in the control's foreground color. The geometric
/// pen scales with the 24-unit view box and keeps its round caps and joins.
pub(crate) fn draw(dc: HDC, icon: Icon, x: i32, y: i32, size: i32, color: COLORREF) {
    // GDI paths take integer coordinates. Keep the original fractional
    // control points in hundredths of a Lucide unit until rasterization.
    const UNITS: i32 = 100;
    let point = |(x, y): (f32, f32)| POINT {
        x: (x * UNITS as f32).round() as i32,
        y: (y * UNITS as f32).round() as i32,
    };
    // SAFETY: SaveDC takes the DC by value; a stale or invalid DC makes it
    // return 0, which is handled below.
    let saved = unsafe { SaveDC(dc) };
    if saved == 0 {
        return;
    }
    let scale = size as f32 / (24 * UNITS) as f32;
    let transform = XFORM {
        eM11: scale,
        eM22: scale,
        eDx: x as f32,
        eDy: y as f32,
        ..Default::default()
    };
    let brush = LOGBRUSH {
        lbStyle: BS_SOLID,
        lbColor: color,
        lbHatch: 0,
    };
    // SAFETY: `brush` and `transform` are locals that outlive the calls that
    // read them, and every point slice passed to PolyBezierTo holds exactly
    // three points. The pen created here is selected into the DC only inside
    // the SaveDC/RestoreDC pair, so RestoreDC selects it back out before it
    // is deleted; the DC itself is taken by value, and a stale one makes the
    // calls fail rather than misbehave.
    unsafe {
        let pen = ExtCreatePen(
            PS_GEOMETRIC | PS_SOLID | PS_ENDCAP_ROUND | PS_JOIN_ROUND,
            (2 * UNITS) as u32,
            &brush,
            None,
        );
        if !pen.is_invalid()
            && SetGraphicsMode(dc, GM_ADVANCED) != 0
            && SetWorldTransform(dc, &transform).as_bool()
        {
            SelectObject(dc, pen);
            if BeginPath(dc).as_bool() {
                for command in icon.0 {
                    let _ = match *command {
                        Move(x, y) => {
                            let p = point((x, y));
                            MoveToEx(dc, p.x, p.y, None)
                        }
                        Line(x, y) => {
                            let p = point((x, y));
                            LineTo(dc, p.x, p.y)
                        }
                        Curve(a, b, end) => PolyBezierTo(dc, &[point(a), point(b), point(end)]),
                        Close => CloseFigure(dc),
                        Path::Circle(x, y, r) => Ellipse(
                            dc,
                            (x - r) * UNITS,
                            (y - r) * UNITS,
                            (x + r) * UNITS,
                            (y + r) * UNITS,
                        ),
                        Path::RoundRect(l, t, r, b) => RoundRect(
                            dc,
                            l * UNITS,
                            t * UNITS,
                            r * UNITS,
                            b * UNITS,
                            2 * UNITS,
                            2 * UNITS,
                        ),
                    };
                }
                if !EndPath(dc).as_bool() || !StrokePath(dc).as_bool() {
                    let _ = AbortPath(dc);
                }
            }
        }
        let _ = RestoreDC(dc, saved);
        if !pen.is_invalid() {
            let _ = DeleteObject(pen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlines_render_in_the_requested_color_and_bounds() {
        let icons = [
            PLUS,
            LINK_2,
            PLAY,
            PAUSE,
            CHECK_CHECK,
            LIST_MINUS,
            CHART_NO_AXES_COLUMN,
            LIST_TREE,
            USERS,
            RADIO,
            CHEVRON_RIGHT,
            CHEVRON_DOWN,
            CHEVRON_UP,
            FILE,
            CHECK,
            X,
            PLUG,
            FOLDER_OPEN,
        ];
        let color = COLORREF(0x00_99_55_22);
        let mut results = Vec::new();
        // Draw into an offscreen bitmap to exercise the Win32 path and DPI
        // transform without needing to launch the app.
        // SAFETY: GDI calls on a memory DC and bitmap made here; the bitmap
        // is selected back out and both are deleted, and the screen DC
        // released, before the block ends.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, 40, 40);
            let old_bitmap = SelectObject(dc, bitmap);
            for size in [16, 24, 32] {
                for icon in icons {
                    let _ = PatBlt(dc, 0, 0, 40, 40, WHITENESS);
                    draw(dc, icon, 3, 3, size, color);
                    let mut painted = 0;
                    let mut outside = 0;
                    for y in 0..40 {
                        for x in 0..40 {
                            if GetPixel(dc, x, y) == color {
                                painted += 1;
                                if !(3..3 + size).contains(&x) || !(3..3 + size).contains(&y) {
                                    outside += 1;
                                }
                            }
                        }
                    }
                    results.push((size, painted, outside));
                }
            }
            SelectObject(dc, old_bitmap);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
        }
        for (index, (size, painted, outside)) in results.into_iter().enumerate() {
            assert!(
                painted >= 5,
                "icon {} at {size}px drew {painted} pixels",
                index % icons.len()
            );
            assert_eq!(
                outside,
                0,
                "icon {} at {size}px exceeded its bounds",
                index % icons.len()
            );
        }
    }
}
