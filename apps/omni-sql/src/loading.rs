//! The loading indicator: the app icon's accretion disk with a glow running
//! around it. The glow passes in front of the core, hides behind it, and the
//! light bent over the top brightens while it is there.
//! Mockup: "Loading animado" in the artifact linked from docs/LAYOUT_0.md.

use std::f32::consts::{PI, TAU};
use std::time::Duration;

use gpui_kit::*;

const CYCLE: Duration = Duration::from_millis(1600);
/// A long query repaints the window all along; this is smooth enough.
const MAX_FPS: f32 = 30.;

/// The glow, as the CSS dashes of the mockup: length (percent of the orbit
/// behind its leading edge), width, color and opacity.
const GLOW: [(f32, f32, u32, f32); 3] = [(30., 4., 0xffb938, 0.45), (14., 4.5, 0xffd06a, 1.), (6., 5., 0xfff4d6, 1.)];

// The icon's geometry, on its 64 × 64 canvas.
const CENTER: (f32, f32) = (32., 34.);
const DISK: (f32, f32) = (28., 7.);

/// The animated disk. `id` tells apart those shown at once. It stays still
/// where the system has animations turned off.
pub fn loading_disc(id: impl Into<ElementId>, size: Pixels) -> impl IntoElement {
    let animation = Animation::new(CYCLE).repeat_synced().with_max_fps(MAX_FPS);
    div().size(size).flex_shrink_0().with_animation(id, animation, |el, t| {
        el.child(canvas(|_, _, _| {}, move |bounds, _, window, cx| paint(bounds, t, cx.reduce_motion(), window)).size_full())
    })
}

/// The disk over its caption, centered in an empty panel.
pub fn loading_panel(id: impl Into<ElementId>, caption: &'static str, color: Hsla) -> impl IntoElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_3()
        .text_sm()
        .text_color(color)
        .child(loading_disc(id, px(56.)))
        .child(caption)
}

/// Turns animations off with Windows' "Animation effects" setting.
pub fn follow_system_motion(cx: &mut App) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SystemParametersInfoW(action: u32, param: u32, out: *mut i32, flags: u32) -> i32;
        }
        const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
        let mut enabled = 1i32;
        // SAFETY: this action writes one BOOL to `out`, which outlives the call.
        let read = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut enabled, 0) } != 0;
        cx.set_reduce_motion(read && enabled == 0);
    }
    #[cfg(not(windows))]
    let _ = cx;
}

fn ellipse(radius: (f32, f32), angle: f32) -> (f32, f32) {
    (CENTER.0 + radius.0 * angle.cos(), CENTER.1 + radius.1 * angle.sin())
}

/// Angles at equal distances along the disk, from its right end through the
/// front: the glow keeps its speed at the narrow ends.
fn orbit() -> &'static [f32; 101] {
    static ORBIT: std::sync::OnceLock<[f32; 101]> = std::sync::OnceLock::new();
    ORBIT.get_or_init(|| {
        const STEPS: usize = 2000;
        let angle = |i: usize| TAU * i as f32 / STEPS as f32;
        let mut length = vec![0f32];
        for i in 1..=STEPS {
            let (a, b) = (ellipse(DISK, angle(i - 1)), ellipse(DISK, angle(i)));
            length.push(length[i - 1] + (b.0 - a.0).hypot(b.1 - a.1));
        }
        std::array::from_fn(|p| angle(length.partition_point(|l| *l < length[STEPS] * p as f32 / 100.).min(STEPS)))
    })
}

/// The angle `percent` of the way around the disk.
fn orbit_angle(percent: f32) -> f32 {
    let p = percent.rem_euclid(100.);
    let (i, rest) = (p as usize, p.fract());
    let o = orbit();
    o[i.min(99)] + (o[i.min(99) + 1] - o[i.min(99)]) * rest
}

/// The pieces of `from..to` (percent of the orbit) in front of the core,
/// which is the first half of every turn.
fn in_front(from: f32, to: f32) -> impl Iterator<Item = (f32, f32)> {
    (-1..=2).map(move |turn| (from.max(turn as f32 * 100.), to.min(turn as f32 * 100. + 50.))).filter(|(a, b)| a < b)
}

/// Brightness of the light over the top when the glow is at `turn` (0 to 1).
fn lens_opacity(turn: f32) -> f32 {
    let ease = |x: f32| x * x * (3. - 2. * x);
    0.45 + 0.55 * match turn {
        t if t < 0.45 => 0.,
        t if t < 0.78 => ease((t - 0.45) / 0.33),
        t => 1. - ease((t - 0.78) / 0.22),
    }
}

fn paint(bounds: Bounds<Pixels>, t: f32, still: bool, window: &mut Window) {
    let scale = bounds.size.width / px(64.);
    let at = |(x, y): (f32, f32)| point(bounds.origin.x + px(x * scale), bounds.origin.y + px(y * scale));
    let mut draw = |mut path: PathBuilder, points: &mut dyn Iterator<Item = (f32, f32)>, closed: bool, color: Hsla| {
        let points: Vec<_> = points.map(at).collect();
        path.add_polygon(&points, closed);
        if let Ok(path) = path.build() {
            window.paint_path(path, color);
        }
    };
    let stroke = |width: f32| PathBuilder::stroke(px(width * scale));
    let color = |hex: u32, opacity: f32| Hsla::from(rgb(hex)).opacity(opacity);
    let arc = |radius: (f32, f32), from: f32, to: f32| (0..=48).map(move |i| ellipse(radius, from + (to - from) * i as f32 / 48.));
    let glow = |from: f32, to: f32| (0..=24).map(move |i| ellipse(DISK, orbit_angle(from + (to - from) * i as f32 / 24.)));

    // Still, the glow rests in the middle of the front.
    let head = 25. + t * 100.;
    let lens = if still { 0.8 } else { lens_opacity((head / 100.).fract()) };

    draw(stroke(4.), &mut arc(DISK, 0., TAU), true, color(0xf7b52c, 0.6));
    for (length, width, hex, opacity) in GLOW {
        draw(stroke(width), &mut glow(head - length, head), false, color(hex, opacity));
    }
    draw(stroke(3.5), &mut arc((20., 20.), PI, TAU), false, color(0xffd06a, lens));
    draw(PathBuilder::fill(), &mut arc((13., 13.), 0., TAU), true, color(0x050505, 1.));
    draw(stroke(1.3), &mut arc((13.5, 13.5), 0., TAU), true, color(0xffe7a8, 1.));
    draw(stroke(5.), &mut arc(DISK, 0., PI), false, color(0xf7b52c, 0.6));
    for (length, width, hex, opacity) in GLOW {
        for (from, to) in in_front(head - length, head) {
            draw(stroke(width), &mut glow(from, to), false, color(hex, opacity));
        }
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI has its own `test` macro.
    use super::{ellipse, in_front, orbit_angle, DISK};

    #[test]
    fn the_glow_shows_in_front_only_on_the_front_half() {
        let parts = |a, b| in_front(a, b).collect::<Vec<_>>();
        assert_eq!(parts(10., 40.), [(10., 40.)]);
        assert_eq!(parts(60., 90.), [], "behind the core");
        assert_eq!(parts(40., 70.), [(40., 50.)], "leaving");
        assert_eq!(parts(90., 120.), [(100., 120.)], "coming back, over the turn");
        assert_eq!(parts(-5., 25.), [(0., 25.)]);
    }

    #[test]
    fn the_orbit_starts_at_the_right_and_passes_in_front_first() {
        let (x, y) = ellipse(DISK, orbit_angle(0.));
        assert!((x - 60.).abs() < 0.1 && (y - 34.).abs() < 0.1);
        let (x, y) = ellipse(DISK, orbit_angle(25.));
        assert!((x - 32.).abs() < 0.2 && (y - 41.).abs() < 0.1, "{x} {y}");
        let (x, _) = ellipse(DISK, orbit_angle(150.));
        assert!((x - 4.).abs() < 0.1);
    }
}
