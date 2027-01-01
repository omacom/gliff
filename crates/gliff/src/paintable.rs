//! Fit the remote view to the window using the surface's actual device scale.
//! Integer decoder zoom keeps exact integer enlargement sharp; GTK handles the
//! remaining fractional fit so mirrored screens fill the available picture area.

use std::cell::{Cell, RefCell};

use gtk::gdk;
use gtk::glib;
use gtk::graphene;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk4 as gtk;

/// How the remote view is fitted into the video widget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FitMode {
    /// Fit the whole remote view inside the widget.
    #[default]
    Fit,
    /// Scale the remote view to fill the widget's height while preserving
    /// aspect ratio, panning horizontally when wider than the widget.
    FitHeight,
}

/// Width of the horizontal edge-panning zone on each side, in logical pixels.
pub const EDGE_PAN_ZONE: f64 = 64.0;
/// Peak horizontal edge-panning speed at the viewport boundary, in logical
/// pixels per second.
pub const EDGE_PAN_MAX_SPEED: f64 = 1200.0;

/// Where the frame is drawn inside the widget, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Device pixels per view pixel.
    pub factor: f64,
}

impl Layout {
    /// The integer zoom to ask of the decoder: the factor when the view
    /// fits, else 1 (a shrunk frame is resampled anyway).
    pub fn zoom(&self) -> u32 {
        if self.factor >= 1.0 {
            self.factor as u32
        } else {
            1
        }
    }

    /// Maximum horizontal pan offset in logical pixels for a viewport of
    /// `viewport_width`. Zero when the frame fits within the viewport width.
    pub fn max_pan_x(&self, viewport_width: f64) -> f64 {
        max_pan_x(self.width, viewport_width)
    }

    /// Map a widget-space point to the remote output's logical coordinates:
    /// invert the frame layout to view pixels, scale to physical stream pixels
    /// (a reduced-resolution stream is stretched to the view box), then divide
    /// by the remote scale, which is what the virtual pointer expects.
    pub fn to_remote(
        self,
        stream: (u32, u32),
        view: (u32, u32),
        device: f64,
        stream_scale: f32,
        point: (f64, f64),
    ) -> (f64, f64) {
        if stream.0 == 0
            || stream.1 == 0
            || view.0 == 0
            || view.1 == 0
            || !self.factor.is_finite()
            || self.factor <= 0.0
            || !device.is_finite()
            || device <= 0.0
        {
            return (0.0, 0.0);
        }
        let (x, y) = point;
        let vx = (x - self.x) / self.factor * device;
        let vy = (y - self.y) / self.factor * device;
        let px = (vx * stream.0 as f64 / view.0 as f64).clamp(0.0, stream.0 as f64);
        let py = (vy * stream.1 as f64 / view.1 as f64).clamp(0.0, stream.1 as f64);
        let scale = stream_scale.max(0.01) as f64;
        (px / scale, py / scale)
    }
}

/// Maximum horizontal pan offset in logical pixels for a fitted frame of
/// `frame_width` inside a viewport of `viewport_width`.
pub fn max_pan_x(frame_width: f64, viewport_width: f64) -> f64 {
    if !frame_width.is_finite()
        || !viewport_width.is_finite()
        || frame_width <= 0.0
        || viewport_width <= 0.0
    {
        return 0.0;
    }
    (frame_width - viewport_width).max(0.0)
}

/// Clamp a horizontal pan offset into `[0.0, max_pan_x]`.
pub fn clamp_pan_x(pan_x: f64, frame_width: f64, viewport_width: f64) -> f64 {
    let max = max_pan_x(frame_width, viewport_width);
    if pan_x.is_nan() {
        return 0.0;
    }
    pan_x.clamp(0.0, max)
}

/// Horizontal edge-panning velocity in logical pixels per second for a pointer
/// at `pointer_x` inside a viewport `viewport_width` wide: negative near the
/// left edge, positive near the right, zero in the center dead-zone.
pub fn edge_pan_velocity(pointer_x: f64, viewport_width: f64) -> f64 {
    if !pointer_x.is_finite() || !viewport_width.is_finite() || viewport_width <= 0.0 {
        return 0.0;
    }
    let zone = EDGE_PAN_ZONE.min(viewport_width / 3.0);
    if zone <= 0.0 {
        return 0.0;
    }
    if pointer_x < zone {
        let t = ((zone - pointer_x.max(0.0)) / zone).clamp(0.0, 1.0);
        -EDGE_PAN_MAX_SPEED * t * t
    } else if pointer_x > viewport_width - zone {
        let t = ((pointer_x.min(viewport_width) - (viewport_width - zone)) / zone).clamp(0.0, 1.0);
        EDGE_PAN_MAX_SPEED * t * t
    } else {
        0.0
    }
}

/// Advance `pan_x` by one frame step at `velocity` over `dt_secs` (capped to
/// 100 ms so a frame hitch never jumps across the screen) and clamp to bounds.
pub fn step_pan_x(
    pan_x: f64,
    velocity: f64,
    dt_secs: f64,
    frame_width: f64,
    viewport_width: f64,
) -> f64 {
    let base = clamp_pan_x(pan_x, frame_width, viewport_width);
    if !velocity.is_finite() || !dt_secs.is_finite() || dt_secs <= 0.0 {
        return base;
    }
    clamp_pan_x(
        base + velocity * dt_secs.min(0.1),
        frame_width,
        viewport_width,
    )
}

/// Starting horizontal pan offset when switching from `Fit` to `FitHeight`.
/// Keeps the remote point under `pointer_x` fixed when the pointer is over the
/// video, or centers the desktop otherwise.
pub fn initial_pan_x(
    view: (u32, u32),
    device: f64,
    width: f64,
    height: f64,
    pointer_x: Option<f64>,
) -> f64 {
    let Some(fh) = layout_with_mode(view, device, width, height, FitMode::FitHeight, 0.0) else {
        return 0.0;
    };
    let max_pan = fh.max_pan_x(width);
    if max_pan <= 0.0 {
        return 0.0;
    }
    if let Some(px) = pointer_x.filter(|v| v.is_finite()) {
        if let Some(fit) = layout(view, device, width, height) {
            if fit.width > 0.0 {
                let u = ((px - fit.x) / fit.width).clamp(0.0, 1.0);
                return clamp_pan_x(u * fh.width - px, fh.width, width);
            }
        }
    }
    max_pan / 2.0
}

/// Logical-pixel horizontal pan delta from a manual scroll gesture. Trackpad
/// (`surface`) events already carry logical pixels; wheel notches step by a
/// fraction of the viewport width.
pub fn manual_pan_scroll_delta(dx: f64, dy: f64, surface: bool, viewport_width: f64) -> f64 {
    let dx = if dx.is_finite() { dx } else { 0.0 };
    let dy = if dy.is_finite() { dy } else { 0.0 };
    let raw = if dx.abs() >= dy.abs() { dx } else { dy };
    if raw == 0.0 {
        return 0.0;
    }
    if surface {
        raw
    } else {
        let step = if viewport_width.is_finite() && viewport_width > 0.0 {
            viewport_width.powf(2.0 / 3.0)
        } else {
            80.0
        };
        raw * step
    }
}

/// Logical-pixel step for a single keyboard pan press.
pub fn keyboard_pan_step(viewport_width: f64) -> f64 {
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return 0.0;
    }
    (viewport_width * 0.15).clamp(48.0, 320.0)
}

/// Fit a `view` (device pixels) into a widget of `width` x `height` logical
/// pixels on a display of `device` scale. Offsets are snapped to device pixels.
pub fn layout(view: (u32, u32), device: f64, width: f64, height: f64) -> Option<Layout> {
    layout_with_mode(view, device, width, height, FitMode::Fit, 0.0)
}

/// Fit a `view` (device pixels) into a widget of `width` x `height` logical
/// pixels on a display of `device` scale under `mode` and horizontal `pan_x`.
pub fn layout_with_mode(
    view: (u32, u32),
    device: f64,
    width: f64,
    height: f64,
    mode: FitMode,
    pan_x: f64,
) -> Option<Layout> {
    let (vw, vh) = (view.0 as f64, view.1 as f64);
    if vw <= 0.0
        || vh <= 0.0
        || width <= 0.0
        || height <= 0.0
        || !device.is_finite()
        || device <= 0.0
    {
        return None;
    }
    let fit = match mode {
        FitMode::Fit => (width * device / vw).min(height * device / vh),
        FitMode::FitHeight => height * device / vh,
    };
    // The smallest even mode gives the compositor's alignment step at this
    // scale. Allow that much slack plus rounding when preserving exact integer
    // sampling; fractional scales can require more than ten device pixels.
    let alignment = hypr_ipc::clean_mode(2, 2, device.clamp(0.5, 4.0) as f32).0;
    let integer = fit.floor();
    let slack = match mode {
        FitMode::Fit => (width * device - vw * integer).min(height * device - vh * integer),
        FitMode::FitHeight => height * device - vh * integer,
    };
    let factor = if integer >= 1.0 && slack < f64::from(alignment) + 1.0 {
        integer
    } else {
        fit
    };
    let (fw, fh) = (vw * factor / device, vh * factor / device);
    let snap = |v: f64| (v * device).floor() / device;
    let x = match mode {
        FitMode::Fit => snap((width - fw) / 2.0),
        FitMode::FitHeight if fw > width => {
            let clamped = clamp_pan_x(pan_x, fw, width);
            if clamped == 0.0 {
                0.0
            } else {
                -clamped
            }
        }
        FitMode::FitHeight => snap((width - fw) / 2.0),
    };
    Some(Layout {
        x,
        y: snap((height - fh) / 2.0),
        width: fw,
        height: fh,
        factor,
    })
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FramePaintable {
        pub texture: RefCell<Option<gdk::Texture>>,
        pub scale: Cell<f64>,
        /// The full-quality fit size in device pixels; the texture is
        /// stretched to it when the stream is scaled down.
        pub view: Cell<(u32, u32)>,
        pub mode: Cell<FitMode>,
        pub pan_x: Cell<f64>,
    }

    impl FramePaintable {
        fn view_or_texture(&self) -> (i32, i32) {
            let (vw, vh) = self.view.get();
            if vw > 0 && vh > 0 {
                return (vw as i32, vh as i32);
            }
            self.texture
                .borrow()
                .as_ref()
                .map_or((0, 0), |t| (t.width(), t.height()))
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FramePaintable {
        const NAME: &'static str = "GliffFramePaintable";
        type Type = super::FramePaintable;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for FramePaintable {}

    impl PaintableImpl for FramePaintable {
        fn intrinsic_width(&self) -> i32 {
            (self.view_or_texture().0 as f64 / self.scale.get().max(f64::EPSILON)).round() as i32
        }

        fn intrinsic_height(&self) -> i32 {
            (self.view_or_texture().1 as f64 / self.scale.get().max(f64::EPSILON)).round() as i32
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let (w, h) = self.view_or_texture();
            if h == 0 {
                return 0.0;
            }
            w as f64 / h as f64
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            let Some(t) = self.texture.borrow().clone() else {
                return;
            };
            let (vw, vh) = self.view_or_texture();
            let Some(l) = layout_with_mode(
                (vw as u32, vh as u32),
                self.scale.get(),
                width,
                height,
                self.mode.get(),
                self.pan_x.get(),
            ) else {
                return;
            };
            let clip = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
            let bounds =
                graphene::Rect::new(l.x as f32, l.y as f32, l.width as f32, l.height as f32);
            snapshot.push_clip(&clip);
            snapshot.append_texture(&t, &bounds);
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    pub struct FramePaintable(ObjectSubclass<imp::FramePaintable>) @implements gdk::Paintable;
}

impl Default for FramePaintable {
    fn default() -> Self {
        let p: Self = glib::Object::new();
        p.imp().scale.set(1.0);
        p
    }
}

impl FramePaintable {
    /// Show `texture` inside a `view`-sized area (device pixels) on a
    /// display of `scale_factor`.
    pub fn set_frame(&self, texture: gdk::Texture, scale_factor: f64, view: (u32, u32)) {
        let imp = self.imp();
        let size_changed = imp.scale.get() != scale_factor || imp.view.get() != view;
        imp.scale.set(scale_factor);
        imp.view.set(view);
        *imp.texture.borrow_mut() = Some(texture);
        if size_changed {
            self.invalidate_size();
        }
        self.invalidate_contents();
    }

    /// Follow a display scale change without waiting for a new frame, so
    /// the drawn rectangle and the pointer mapping agree.
    pub fn set_scale(&self, scale_factor: f64) {
        let imp = self.imp();
        if imp.scale.get() != scale_factor {
            imp.scale.set(scale_factor);
            self.invalidate_size();
            self.invalidate_contents();
        }
    }

    /// Update the display fit mode and horizontal pan offset without
    /// altering the stream's intrinsic size.
    pub fn set_viewport(&self, mode: FitMode, pan_x: f64) {
        let imp = self.imp();
        let pan_x = if pan_x.is_finite() {
            pan_x.max(0.0)
        } else {
            0.0
        };
        if imp.mode.get() != mode || imp.pan_x.get() != pan_x {
            imp.mode.set(mode);
            imp.pan_x.set(pan_x);
            self.invalidate_contents();
        }
    }

    /// Show nothing, as when no machine is connected.
    pub fn clear(&self) {
        let imp = self.imp();
        imp.view.set((0, 0));
        if imp.texture.borrow_mut().take().is_some() {
            self.invalidate_size();
            self.invalidate_contents();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_when_the_widget_has_room() {
        let l = layout((2560, 1440), 2.0, 2560.0, 1440.0).unwrap();
        assert_eq!(l.factor, 2.0);
        assert_eq!((l.x, l.y, l.width, l.height), (0.0, 0.0, 2560.0, 1440.0));
    }

    #[test]
    fn fits_when_two_does_not_fit() {
        let l = layout((2560, 1440), 2.0, 2560.0, 1400.0).unwrap();
        assert!((l.height - 1400.0).abs() < 0.001);
        assert!((l.width - 2488.888888).abs() < 0.001);
        assert_eq!(l.y, 0.0);
    }

    #[test]
    fn shrinks_fractionally_when_too_small() {
        let l = layout((2560, 1440), 1.0, 1280.0, 1000.0).unwrap();
        assert_eq!(l.factor, 0.5);
        assert_eq!((l.width, l.height), (1280.0, 720.0));
        assert_eq!((l.x, l.y), (0.0, 140.0));
    }

    #[test]
    fn offsets_snap_to_device_pixels() {
        let l = layout((1001, 601), 2.0, 1000.0, 600.0).unwrap();
        assert_eq!(l.x * 2.0, (l.x * 2.0).floor());
        assert_eq!(l.y * 2.0, (l.y * 2.0).floor());
    }

    #[test]
    fn zoom_is_the_integer_factor_or_one() {
        assert_eq!(layout((2560, 1440), 2.0, 2560.0, 1440.0).unwrap().zoom(), 2);
        assert_eq!(layout((2560, 1440), 2.0, 2560.0, 1400.0).unwrap().zoom(), 1);
        assert_eq!(layout((2560, 1440), 1.0, 1280.0, 1000.0).unwrap().zoom(), 1);
    }

    #[test]
    fn ultrawide_mirror_fills_matching_window() {
        let l = layout((3840, 1080), 1.0, 5120.0, 1440.0).unwrap();
        assert_eq!((l.width, l.height), (5120.0, 1440.0));
        assert_eq!((l.x, l.y), (0.0, 0.0));
    }

    #[test]
    fn fractional_surface_scale_fills_the_window() {
        let l = layout((1920, 1080), 1.2, 1600.0, 900.0).unwrap();
        assert_eq!((l.width, l.height), (1600.0, 900.0));
        assert_eq!((l.x, l.y), (0.0, 0.0));
        assert_eq!(l.zoom(), 1);
    }

    #[test]
    fn nearly_exact_modes_keep_integer_sampling() {
        for (device, width, height) in [(1.0, 1601.0, 901.0), (1.25, 1287.0, 727.0)] {
            let l = layout((1600, 900), device, width, height).unwrap();
            assert_eq!(l.factor, 1.0);
            assert_eq!(l.width * device, 1600.0);
            assert_eq!(l.height * device, 900.0);
        }
    }

    #[test]
    fn mode_alignment_slack_tracks_fractional_scale() {
        for device in [1.125, 1.25, 1.4, 1.75, 1.8, 2.5, 3.875] {
            let physical = (1410, 796);
            let view = hypr_ipc::clean_mode(physical.0, physical.1, device as f32);
            let l = layout(view, device, 1410.5 / device, 796.25 / device).unwrap();
            assert_eq!(l.factor, 1.0, "scale {device}, view {view:?}");
        }
    }

    #[test]
    fn below_one_scale_preserves_drawing_and_pointer_coordinates() {
        let device = 0.8;
        let l = layout((1920, 1080), device, 2400.0, 1350.0).unwrap();
        assert_eq!((l.width, l.height), (2400.0, 1350.0));
        assert_eq!(l.width / l.factor * device, 1920.0);
        assert_eq!(l.height / l.factor * device, 1080.0);
    }

    #[test]
    fn empty_inputs_have_no_layout() {
        assert!(layout((0, 0), 2.0, 100.0, 100.0).is_none());
        assert!(layout((10, 10), 2.0, 0.0, 100.0).is_none());
        assert!(layout_with_mode((0, 0), 1.0, 100.0, 100.0, FitMode::FitHeight, 0.0).is_none());
        assert!(layout_with_mode((10, 10), 1.0, 100.0, 0.0, FitMode::FitHeight, 0.0).is_none());
    }

    fn fit_height(view: (u32, u32), device: f64, width: f64, height: f64, pan_x: f64) -> Layout {
        layout_with_mode(view, device, width, height, FitMode::FitHeight, pan_x).unwrap()
    }

    #[test]
    fn fit_mode_defaults_to_fit_and_ignores_pan() {
        assert_eq!(FitMode::default(), FitMode::Fit);
        assert_eq!(
            layout_with_mode((3440, 1440), 1.0, 1280.0, 800.0, FitMode::Fit, 500.0),
            layout((3440, 1440), 1.0, 1280.0, 800.0)
        );
    }

    #[test]
    fn fit_height_scales_ultrawide_to_fill_viewport_height_preserving_aspect() {
        let l = fit_height((3440, 1440), 1.0, 1280.0, 800.0, 0.0);
        assert!((l.height - 800.0).abs() < 1e-9);
        assert!((l.width - 3440.0 * 800.0 / 1440.0).abs() < 1e-9);
        assert!((l.width / l.height - 3440.0 / 1440.0).abs() < 1e-9);
        assert_eq!((l.x, l.y), (0.0, 0.0));
        assert!((l.max_pan_x(1280.0) - (l.width - 1280.0)).abs() < 1e-9);
    }

    #[test]
    fn fit_height_scales_super_ultrawide_with_hidpi_scale() {
        let l = fit_height((5120, 1440), 2.0, 1440.0, 900.0, 0.0);
        assert_eq!(l.factor, 1.25);
        assert_eq!((l.width, l.height), (3200.0, 900.0));
        assert_eq!((l.x, l.y), (0.0, 0.0));
        assert_eq!(l.max_pan_x(1440.0), 1760.0);
    }

    #[test]
    fn fit_height_fractional_surface_scale_preserves_aspect_and_fills_height() {
        let l = fit_height((3440, 1440), 1.25, 1280.0, 720.0, 0.0);
        assert_eq!(l.factor, 0.625);
        assert_eq!((l.width, l.height), (1720.0, 720.0));
        assert_eq!(l.max_pan_x(1280.0), 440.0);
    }

    #[test]
    fn fit_height_centers_narrower_view_without_overflow() {
        let fit = layout((1920, 1080), 1.0, 1600.0, 800.0).unwrap();
        let fh = fit_height((1920, 1080), 1.0, 1600.0, 800.0, 250.0);
        assert_eq!(fh, fit);
        assert_eq!(fh.max_pan_x(1600.0), 0.0);
        assert!(fh.x > 0.0);
    }

    #[test]
    fn fit_height_preserves_integer_sampling_near_exact_height() {
        let l = fit_height((3840, 1080), 1.0, 1280.0, 1081.0, 0.0);
        assert_eq!(l.factor, 1.0);
        assert_eq!((l.width, l.height), (3840.0, 1080.0));
        assert_eq!(l.zoom(), 1);
    }

    #[test]
    fn fit_height_zoom_uses_height_factor() {
        let fit = layout((2560, 720), 2.0, 1280.0, 720.0).unwrap();
        let fh = fit_height((2560, 720), 2.0, 1280.0, 720.0, 0.0);
        assert_eq!(fit.zoom(), 1);
        assert_eq!(fh.factor, 2.0);
        assert_eq!(fh.zoom(), 2);
        assert_eq!((fh.width, fh.height), (2560.0, 720.0));
    }

    #[test]
    fn pan_clamping_bounds_negative_overflow_and_non_finite() {
        assert_eq!(clamp_pan_x(-10.0, 2000.0, 1280.0), 0.0);
        assert_eq!(clamp_pan_x(300.0, 2000.0, 1280.0), 300.0);
        assert_eq!(clamp_pan_x(999.0, 2000.0, 1280.0), 720.0);
        assert_eq!(clamp_pan_x(f64::NAN, 2000.0, 1280.0), 0.0);
        assert_eq!(clamp_pan_x(f64::NEG_INFINITY, 2000.0, 1280.0), 0.0);
        assert_eq!(clamp_pan_x(f64::INFINITY, 2000.0, 1280.0), 720.0);
        assert_eq!(clamp_pan_x(50.0, 1000.0, 1280.0), 0.0);
        assert_eq!(max_pan_x(2000.0, 0.0), 0.0);
        assert_eq!(max_pan_x(f64::NAN, 1280.0), 0.0);
    }

    #[test]
    fn fit_height_layout_x_clamps_pan_at_both_edges() {
        let neg = fit_height((3440, 1440), 1.0, 1280.0, 800.0, -50.0);
        assert_eq!(neg.x, 0.0);
        assert!(!neg.x.is_sign_negative());

        let mid = fit_height((3440, 1440), 1.0, 1280.0, 800.0, 250.0);
        assert_eq!(mid.x, -250.0);

        let far = fit_height((3440, 1440), 1.0, 1280.0, 800.0, 9999.0);
        assert!((far.x + far.width - 1280.0).abs() < 1e-9);
        assert!((far.x + far.max_pan_x(1280.0)).abs() < 1e-9);
    }

    #[test]
    fn initial_pan_centers_without_pointer_and_preserves_focus_with_pointer() {
        let view = (5120, 1440);
        let (device, width, height) = (2.0, 1440.0, 900.0);
        assert_eq!(initial_pan_x(view, device, width, height, None), 880.0);
        assert_eq!(initial_pan_x(view, device, width, height, Some(0.0)), 0.0);
        assert_eq!(
            initial_pan_x(view, device, width, height, Some(width)),
            1760.0
        );
        assert_eq!(
            initial_pan_x(view, device, width, height, Some(width / 2.0)),
            880.0
        );

        let px = 1080.0;
        let pan = initial_pan_x(view, device, width, height, Some(px));
        let fit = layout(view, device, width, height).unwrap();
        let fh = fit_height(view, device, width, height, pan);
        let (fit_rx, _) = fit.to_remote(view, view, device, 1.0, (px, height / 2.0));
        let (fh_rx, _) = fh.to_remote(view, view, device, 1.0, (px, height / 2.0));
        assert!((fit_rx - fh_rx).abs() < 1e-6);

        assert_eq!(initial_pan_x((1920, 1080), 1.0, 1600.0, 800.0, None), 0.0);
    }

    #[test]
    fn edge_pan_velocity_is_zero_in_center_and_at_zone_boundaries() {
        let width = 1280.0;
        assert_eq!(edge_pan_velocity(width / 2.0, width), 0.0);
        assert_eq!(edge_pan_velocity(EDGE_PAN_ZONE, width), 0.0);
        assert_eq!(edge_pan_velocity(width - EDGE_PAN_ZONE, width), 0.0);
    }

    #[test]
    fn edge_pan_velocity_accelerates_smoothly_toward_edges_with_correct_sign() {
        let width = 1280.0;
        assert_eq!(edge_pan_velocity(0.0, width), -EDGE_PAN_MAX_SPEED);
        assert_eq!(edge_pan_velocity(width, width), EDGE_PAN_MAX_SPEED);
        assert_eq!(edge_pan_velocity(-25.0, width), -EDGE_PAN_MAX_SPEED);
        assert_eq!(edge_pan_velocity(width + 25.0, width), EDGE_PAN_MAX_SPEED);

        let left_half = edge_pan_velocity(EDGE_PAN_ZONE / 2.0, width);
        let right_half = edge_pan_velocity(width - EDGE_PAN_ZONE / 2.0, width);
        assert!((left_half - (-0.25 * EDGE_PAN_MAX_SPEED)).abs() < 1e-9);
        assert!((right_half - (0.25 * EDGE_PAN_MAX_SPEED)).abs() < 1e-9);

        assert!(edge_pan_velocity(10.0, width) < edge_pan_velocity(30.0, width));
        assert!(edge_pan_velocity(width - 10.0, width) > edge_pan_velocity(width - 30.0, width));
        assert!(
            (edge_pan_velocity(width - 18.0, width) + edge_pan_velocity(18.0, width)).abs() < 1e-9
        );
    }

    #[test]
    fn edge_pan_velocity_handles_narrow_and_invalid_viewports() {
        let narrow = 90.0;
        assert_eq!(edge_pan_velocity(45.0, narrow), 0.0);
        assert!(edge_pan_velocity(10.0, narrow) < 0.0);
        assert!(edge_pan_velocity(80.0, narrow) > 0.0);

        assert_eq!(edge_pan_velocity(10.0, 0.0), 0.0);
        assert_eq!(edge_pan_velocity(10.0, -100.0), 0.0);
        assert_eq!(edge_pan_velocity(f64::NAN, 1280.0), 0.0);
        assert_eq!(edge_pan_velocity(10.0, f64::INFINITY), 0.0);
    }

    #[test]
    fn step_pan_advances_and_clamps_including_dt_cap() {
        assert_eq!(step_pan_x(100.0, 500.0, 0.05, 2000.0, 1280.0), 125.0);
        assert_eq!(step_pan_x(100.0, -500.0, 0.05, 2000.0, 1280.0), 75.0);
        assert_eq!(step_pan_x(700.0, 500.0, 0.1, 2000.0, 1280.0), 720.0);
        assert_eq!(step_pan_x(10.0, -500.0, 0.1, 2000.0, 1280.0), 0.0);
        // Huge dt hitch is capped to 100 ms.
        assert_eq!(step_pan_x(100.0, 1000.0, 5.0, 2000.0, 1280.0), 200.0);
        assert_eq!(step_pan_x(100.0, 1000.0, 0.0, 2000.0, 1280.0), 100.0);
        assert_eq!(step_pan_x(100.0, 1000.0, -0.5, 2000.0, 1280.0), 100.0);
        assert_eq!(step_pan_x(100.0, 1000.0, f64::NAN, 2000.0, 1280.0), 100.0);
    }

    #[test]
    fn to_remote_maps_fit_height_accurately_across_pan_positions() {
        let view = (3440, 1440);
        let (device, width, height) = (1.0, 1280.0, 800.0);

        let left = fit_height(view, device, width, height, 0.0);
        assert_eq!(
            left.to_remote(view, view, device, 1.0, (0.0, 0.0)),
            (0.0, 0.0)
        );
        let (rx, ry) = left.to_remote(view, view, device, 1.0, (1280.0, 400.0));
        assert!((rx - 2304.0).abs() < 1e-6);
        assert!((ry - 720.0).abs() < 1e-6);

        let mid = fit_height(view, device, width, height, 300.0);
        let (rx, ry) = mid.to_remote(view, view, device, 1.0, (0.0, 0.0));
        assert!((rx - 540.0).abs() < 1e-6);
        assert_eq!(ry, 0.0);
        let (rx, ry) = mid.to_remote(view, view, device, 1.0, (640.0, 400.0));
        assert!((rx - 1692.0).abs() < 1e-6);
        assert!((ry - 720.0).abs() < 1e-6);

        let max_pan = left.max_pan_x(width);
        let right = fit_height(view, device, width, height, max_pan);
        let (rx, ry) = right.to_remote(view, view, device, 1.0, (1280.0, 800.0));
        assert!((rx - 3440.0).abs() < 1e-6);
        assert!((ry - 1440.0).abs() < 1e-6);
        let (rx, ry) = right.to_remote(view, view, device, 1.0, (0.0, 0.0));
        assert!((rx - 1136.0).abs() < 1e-6);
        assert_eq!(ry, 0.0);
    }

    #[test]
    fn to_remote_accounts_for_hidpi_reduced_stream_and_remote_scale() {
        let view = (5120, 1440);
        let stream = (2560, 720);
        let (device, width, height) = (2.0, 1440.0, 900.0);

        let center = fit_height(view, device, width, height, 880.0);
        let (rx, ry) = center.to_remote(stream, view, device, 2.0, (720.0, 450.0));
        assert!((rx - 640.0).abs() < 1e-6);
        assert!((ry - 180.0).abs() < 1e-6);

        let right = fit_height(view, device, width, height, 1760.0);
        let (rx, ry) = right.to_remote(stream, view, device, 2.0, (1440.0, 900.0));
        assert!((rx - 1280.0).abs() < 1e-6);
        assert!((ry - 360.0).abs() < 1e-6);
        // Coordinates outside the widget clamp cleanly to remote output bounds.
        assert_eq!(
            right.to_remote(stream, view, device, 2.0, (2000.0, 2000.0)),
            (1280.0, 360.0)
        );
        let left = fit_height(view, device, width, height, 0.0);
        assert_eq!(
            left.to_remote(stream, view, device, 2.0, (-100.0, -100.0)),
            (0.0, 0.0)
        );
    }

    #[test]
    fn manual_pan_scroll_and_keyboard_step_helpers() {
        assert_eq!(manual_pan_scroll_delta(14.5, -2.0, true, 1280.0), 14.5);
        assert_eq!(manual_pan_scroll_delta(1.0, -12.0, true, 1280.0), -12.0);
        let wheel = manual_pan_scroll_delta(0.0, 1.0, false, 1280.0);
        assert!((wheel - 1280.0_f64.powf(2.0 / 3.0)).abs() < 1e-9);
        assert_eq!(manual_pan_scroll_delta(0.0, 0.0, true, 1280.0), 0.0);
        assert_eq!(manual_pan_scroll_delta(f64::NAN, 0.0, true, 1280.0), 0.0);

        assert_eq!(keyboard_pan_step(1280.0), 192.0);
        assert_eq!(keyboard_pan_step(100.0), 48.0);
        assert_eq!(keyboard_pan_step(4000.0), 320.0);
        assert_eq!(keyboard_pan_step(0.0), 0.0);
        assert_eq!(keyboard_pan_step(f64::NAN), 0.0);
    }
}
