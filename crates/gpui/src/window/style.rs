#[cfg(debug_assertions)]
use crate::BorderStyle;
use crate::{
    App, Background, Bounds, Corners, Edges, Fill, Hsla, Pixels, Style, Window,
    color::BackgroundTag, quad,
};

/// Use this struct for interfacing with the 'debug_below' styling from your own elements.
/// If a parent element has this style set on it, then this struct will be set as a global in
/// GPUI.
#[cfg(debug_assertions)]
pub struct DebugBelow;

#[cfg(debug_assertions)]
impl crate::Global for DebugBelow {}

impl Style {
    /// Paints the background of an element styled with this style.
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        let corner_radii = self
            .corner_radii
            .to_pixels(window.rem_size())
            .clamp_radii_for_quad_size(bounds.size);
        let group_opacity = self.group_opacity.unwrap_or(1.0);

        // The element's own blur filters what is behind it, so it goes before the
        // group's empty layer. As with CSS `opacity`, it still fades with the group.
        if self.backdrop_blur.0 > 0. && group_opacity > 0. {
            window.with_element_opacity(Some(group_opacity.min(1.)), |window| {
                window.paint_backdrop_blur(bounds, corner_radii, self.backdrop_blur)
            });
        }

        window.paint_opacity_group(group_opacity, |window| {
            self.paint_in_group(bounds, corner_radii, window, cx, continuation)
        });
    }

    fn paint_in_group(
        &self,
        bounds: Bounds<Pixels>,
        corner_radii: Corners<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        #[cfg(debug_assertions)]
        if self.debug_below {
            cx.set_global(DebugBelow)
        }

        let rem_size = window.rem_size();

        #[cfg(debug_assertions)]
        if self.debug || cx.has_global::<DebugBelow>() {
            window.paint_quad(crate::outline(bounds, crate::red(), BorderStyle::default()));
        }

        window.paint_drop_shadows(bounds, corner_radii, &self.box_shadow);

        let background_quad = |background: Background, mut border_color: Hsla| {
            border_color.a = 0.;
            quad(
                bounds,
                corner_radii,
                background,
                Edges::default(),
                border_color,
                self.border_style,
            )
        };
        match &self.background {
            Some(Fill::Color(color)) if !color.is_transparent() => {
                let border_color = match color.tag {
                    BackgroundTag::Solid
                    | BackgroundTag::PatternSlash
                    | BackgroundTag::Checkerboard => color.solid,

                    BackgroundTag::LinearGradient
                    | BackgroundTag::RadialGradient
                    | BackgroundTag::MultiStopLinearGradient
                    | BackgroundTag::MultiStopRadialGradient => color
                        .colors
                        .first()
                        .map(|stop| stop.color)
                        .unwrap_or_default(),
                };
                window.paint_quad(background_quad(*color, border_color));
            }
            Some(Fill::MultiStopGradient(gradient)) if !gradient.is_transparent() => {
                window.paint_multi_stop_gradient(
                    background_quad(Background::default(), gradient.first_color()),
                    gradient,
                );
            }
            Some(Fill::Color(_) | Fill::MultiStopGradient(_)) | None => {}
        }

        window.paint_inset_shadows(bounds, corner_radii, &self.box_shadow);

        continuation(window, cx);

        if self.is_border_visible() {
            let border_widths = self.border_widths.to_pixels(rem_size);
            let mut background = self.border_color.unwrap_or_default();
            background.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background,
                border_widths,
                self.border_color.unwrap_or_default(),
                self.border_style,
            ));
        }

        #[cfg(debug_assertions)]
        if self.debug_below {
            cx.remove_global::<DebugBelow>();
        }
    }

    fn is_border_visible(&self) -> bool {
        self.border_color
            .is_some_and(|color| !color.is_transparent())
            && self.border_widths.any(|length| !length.is_zero())
    }
}
