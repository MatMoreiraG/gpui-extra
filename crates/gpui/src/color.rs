use crate::{Bounds, Point, Size};
use anyhow::{Context as _, bail};
use gpui_util::canonical_float_bits;
use schemars::{JsonSchema, json_schema};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Visitor},
};
use std::borrow::Cow;
use std::{
    fmt::{self, Display, Formatter},
    hash::{Hash, Hasher},
};

/// Convert an RGB hex color code number to a color type
pub fn rgb(hex: u32) -> Rgba {
    let [_, r, g, b] = hex.to_be_bytes().map(|b| (b as f32) / 255.0);
    Rgba { r, g, b, a: 1.0 }
}

/// Convert an RGBA hex color code number to [`Rgba`]
pub fn rgba(hex: u32) -> Rgba {
    let [r, g, b, a] = hex.to_be_bytes().map(|b| (b as f32) / 255.0);
    Rgba { r, g, b, a }
}

/// Swap from RGBA with premultiplied alpha to BGRA
pub fn swap_rgba_pa_to_bgra(color: &mut [u8]) {
    color.swap(0, 2);
    unpremultiply(color);
}

/// Multiplies the color channels by the alpha in the last channel, rounding to nearest.
#[inline]
pub fn premultiply(color: &mut [u8; 4]) {
    let [channels @ .., alpha] = color;
    for channel in channels {
        *channel = ((u16::from(*channel) * u16::from(*alpha) + 127) / 255) as u8;
    }
}

pub(crate) fn unpremultiply(color: &mut [u8]) {
    if color[3] > 0 && color[3] < 255 {
        let a = color[3] as f32 / 255.;
        // Not `round()`, since SSE2 has no rounding instruction.
        color[0] = (color[0] as f32 / a + 0.5) as u8;
        color[1] = (color[1] as f32 / a + 0.5) as u8;
        color[2] = (color[2] as f32 / a + 0.5) as u8;
    }
}

/// An RGBA color
#[derive(PartialEq, Clone, Copy, Default)]
#[repr(C)]
pub struct Rgba {
    /// The red component of the color, in the range 0.0 to 1.0
    pub r: f32,
    /// The green component of the color, in the range 0.0 to 1.0
    pub g: f32,
    /// The blue component of the color, in the range 0.0 to 1.0
    pub b: f32,
    /// The alpha component of the color, in the range 0.0 to 1.0
    pub a: f32,
}

impl fmt::Debug for Rgba {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "rgba({:#010x})", u32::from(*self))
    }
}

impl Rgba {
    /// Create a new [`Rgba`] color by blending this and another color together
    pub fn blend(&self, other: Rgba) -> Self {
        if other.a >= 1.0 {
            other
        } else if other.a <= 0.0 {
            *self
        } else {
            Rgba {
                r: (self.r * (1.0 - other.a)) + (other.r * other.a),
                g: (self.g * (1.0 - other.a)) + (other.g * other.a),
                b: (self.b * (1.0 - other.a)) + (other.b * other.a),
                a: self.a,
            }
        }
    }

    /// Returns a new RGBA color with the same red, green and blue channels, but
    /// with a new alpha value.
    ///
    /// Example:
    /// ```
    /// use gpui::rgba;
    /// let color = rgba(0xFF0000FF);
    /// let faded = color.alpha(0.25);
    /// assert_eq!(faded.a, 0.25);
    /// ```
    ///
    /// This will return a red color with 25% opacity.
    ///
    /// Example:
    /// ```
    /// use gpui::rgba;
    /// let color = rgba(0x3399FFCC);
    /// let transparent = color.alpha(0.0);
    /// assert_eq!(transparent.a, 0.0);
    /// ```
    ///
    /// This will return the same blue color, fully transparent.
    pub fn alpha(&self, a: f32) -> Self {
        Rgba {
            r: self.r,
            g: self.g,
            b: self.b,
            a: a.clamp(0., 1.),
        }
    }

    /// Returns a new RGBA color with the same red, green, and blue channels,
    /// but with the alpha channel multiplied by the given factor.
    ///
    /// Example:
    /// ```
    /// use gpui::rgba;
    /// let color = rgba(0xFF0000FF); // Fully opaque red
    /// let faded = color.opacity(0.5);
    /// assert_eq!(faded.a, 0.5);
    /// ```
    ///
    /// This will return a red color with 50% opacity.
    ///
    /// Example:
    /// ```
    /// use gpui::rgba;
    /// let color = rgba(0x3399FFCC); // A light blue with 80% opacity
    /// let faded = color.opacity(0.5);
    /// assert!((faded.a - 0.4).abs() < 1e-6);
    /// ```
    ///
    /// This will return the same blue color scaled down to 40% opacity.
    pub fn opacity(&self, factor: f32) -> Self {
        Rgba {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a * factor.clamp(0., 1.),
        }
    }
}

impl From<Rgba> for u32 {
    fn from(rgba: Rgba) -> Self {
        let Rgba { r, g, b, a } = rgba;
        u32::from_be_bytes([r, g, b, a].map(|channel| (channel * 255.0).round() as u8))
    }
}

struct RgbaVisitor;

impl Visitor<'_> for RgbaVisitor {
    type Value = Rgba;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a string in the format #rrggbb or #rrggbbaa")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Rgba, E> {
        Rgba::try_from(value).map_err(E::custom)
    }
}

impl JsonSchema for Rgba {
    fn schema_name() -> Cow<'static, str> {
        "Rgba".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        json_schema!({
            "type": "string",
            "pattern": "^#([0-9a-fA-F]{3}|[0-9a-fA-F]{4}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$"
        })
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(RgbaVisitor)
    }
}

impl Serialize for Rgba {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let r = (self.r * 255.0).round() as u8;
        let g = (self.g * 255.0).round() as u8;
        let b = (self.b * 255.0).round() as u8;
        let a = (self.a * 255.0).round() as u8;

        let s = format!("#{r:02x}{g:02x}{b:02x}{a:02x}");
        serializer.serialize_str(&s)
    }
}

impl From<Hsla> for Rgba {
    fn from(color: Hsla) -> Self {
        let h = color.h;
        let s = color.s;
        let l = color.l;

        let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
        let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
        let m = l - c / 2.0;
        let cm = c + m;
        let xm = x + m;

        let (r, g, b) = match (h * 6.0).floor() as i32 {
            0 | 6 => (cm, xm, m),
            1 => (xm, cm, m),
            2 => (m, cm, xm),
            3 => (m, xm, cm),
            4 => (xm, m, cm),
            _ => (cm, m, xm),
        };

        Rgba {
            r: r.clamp(0., 1.),
            g: g.clamp(0., 1.),
            b: b.clamp(0., 1.),
            a: color.a,
        }
    }
}

impl TryFrom<&'_ str> for Rgba {
    type Error = anyhow::Error;

    fn try_from(value: &'_ str) -> Result<Self, Self::Error> {
        const RGB: usize = "rgb".len();
        const RGBA: usize = "rgba".len();
        const RRGGBB: usize = "rrggbb".len();
        const RRGGBBAA: usize = "rrggbbaa".len();

        const EXPECTED_FORMATS: &str = "Expected #rgb, #rgba, #rrggbb, or #rrggbbaa";
        const INVALID_UNICODE: &str = "invalid unicode characters in color";

        let Some(("", hex)) = value.trim().split_once('#') else {
            bail!("invalid RGBA hex color: '{value}'. {EXPECTED_FORMATS}");
        };

        let (r, g, b, a) = match hex.len() {
            RGB | RGBA => {
                let r = u8::from_str_radix(
                    hex.get(0..1).with_context(|| {
                        format!("{INVALID_UNICODE}: r component of #rgb/#rgba for value: '{value}'")
                    })?,
                    16,
                )?;
                let g = u8::from_str_radix(
                    hex.get(1..2).with_context(|| {
                        format!("{INVALID_UNICODE}: g component of #rgb/#rgba for value: '{value}'")
                    })?,
                    16,
                )?;
                let b = u8::from_str_radix(
                    hex.get(2..3).with_context(|| {
                        format!("{INVALID_UNICODE}: b component of #rgb/#rgba for value: '{value}'")
                    })?,
                    16,
                )?;
                let a = if hex.len() == RGBA {
                    u8::from_str_radix(
                        hex.get(3..4).with_context(|| {
                            format!("{INVALID_UNICODE}: a component of #rgba for value: '{value}'")
                        })?,
                        16,
                    )?
                } else {
                    0xf
                };

                /// Duplicates a given hex digit.
                /// E.g., `0xf` -> `0xff`.
                const fn duplicate(value: u8) -> u8 {
                    (value << 4) | value
                }

                (duplicate(r), duplicate(g), duplicate(b), duplicate(a))
            }
            RRGGBB | RRGGBBAA => {
                let r = u8::from_str_radix(
                    hex.get(0..2).with_context(|| {
                        format!(
                            "{}: r component of #rrggbb/#rrggbbaa for value: '{}'",
                            INVALID_UNICODE, value
                        )
                    })?,
                    16,
                )?;
                let g = u8::from_str_radix(
                    hex.get(2..4).with_context(|| {
                        format!(
                            "{INVALID_UNICODE}: g component of #rrggbb/#rrggbbaa for value: '{value}'"
                        )
                    })?,
                    16,
                )?;
                let b = u8::from_str_radix(
                    hex.get(4..6).with_context(|| {
                        format!(
                            "{INVALID_UNICODE}: b component of #rrggbb/#rrggbbaa for value: '{value}'"
                        )
                    })?,
                    16,
                )?;
                let a = if hex.len() == RRGGBBAA {
                    u8::from_str_radix(
                        hex.get(6..8).with_context(|| {
                            format!(
                                "{INVALID_UNICODE}: a component of #rrggbbaa for value: '{value}'"
                            )
                        })?,
                        16,
                    )?
                } else {
                    0xff
                };
                (r, g, b, a)
            }
            _ => bail!("invalid RGBA hex color: '{value}'. {EXPECTED_FORMATS}"),
        };

        Ok(Rgba {
            r: r as f32 / 255.,
            g: g as f32 / 255.,
            b: b as f32 / 255.,
            a: a as f32 / 255.,
        })
    }
}

/// An HSLA color
#[derive(Default, Copy, Clone, Debug)]
#[repr(C)]
pub struct Hsla {
    /// Hue, in a range from 0 to 1
    pub h: f32,

    /// Saturation, in a range from 0 to 1
    pub s: f32,

    /// Lightness, in a range from 0 to 1
    pub l: f32,

    /// Alpha, in a range from 0 to 1
    pub a: f32,
}

#[cfg(feature = "proptest")]
mod property {
    use super::Hsla;
    use proptest::prelude::*;

    impl Hsla {
        /// Proptest [`Strategy`] that produces opaque colors (i.e. alpha = 1).
        ///
        /// For truly arbitrary colors, use the [`Arbitrary`] implementation.
        pub fn opaque_strategy() -> impl Strategy<Value = Self> {
            (0.0f32..=1.0, 0.0f32..=1.0, 0.0f32..=1.0).prop_map(|(h, s, l)| Hsla { h, s, l, a: 1. })
        }
    }

    impl Arbitrary for Hsla {
        type Strategy = BoxedStrategy<Self>;
        type Parameters = ();

        fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
            (0.0f32..=1.0, 0.0f32..=1.0, 0.0f32..=1.0, 0.0f32..=1.0)
                .prop_map(|(h, s, l, a)| Hsla { h, s, l, a })
                .boxed()
        }
    }
}

impl PartialEq for Hsla {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl PartialOrd for Hsla {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Hsla {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let Self { h, s, l, a } = self;
        h.total_cmp(&other.h)
            .then(s.total_cmp(&other.s))
            .then(l.total_cmp(&other.l))
            .then(a.total_cmp(&other.a))
    }
}

impl Eq for Hsla {}

impl Hash for Hsla {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self { h, s, l, a } = self;
        state.write_u32(u32::from_be_bytes(h.to_be_bytes()));
        state.write_u32(u32::from_be_bytes(s.to_be_bytes()));
        state.write_u32(u32::from_be_bytes(l.to_be_bytes()));
        state.write_u32(u32::from_be_bytes(a.to_be_bytes()));
    }
}

impl Display for Hsla {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hsla({:.2}, {:.2}%, {:.2}%, {:.2})",
            self.h * 360.,
            self.s * 100.,
            self.l * 100.,
            self.a
        )
    }
}

/// Construct an [`Hsla`] object from plain values
pub const fn hsla(h: f32, s: f32, l: f32, a: f32) -> Hsla {
    Hsla {
        h: h.clamp(0., 1.),
        s: s.clamp(0., 1.),
        l: l.clamp(0., 1.),
        a: a.clamp(0., 1.),
    }
}

/// Pure black in [`Hsla`]
pub const fn black() -> Hsla {
    Hsla {
        h: 0.,
        s: 0.,
        l: 0.,
        a: 1.,
    }
}

/// Transparent black in [`Hsla`]
pub const fn transparent_black() -> Hsla {
    Hsla {
        h: 0.,
        s: 0.,
        l: 0.,
        a: 0.,
    }
}

/// Transparent white in [`Hsla`]
pub const fn transparent_white() -> Hsla {
    Hsla {
        h: 0.,
        s: 0.,
        l: 1.,
        a: 0.,
    }
}

/// Opaque grey in [`Hsla`], values will be clamped to the range [0, 1]
pub const fn opaque_grey(lightness: f32, opacity: f32) -> Hsla {
    Hsla {
        h: 0.,
        s: 0.,
        l: lightness.clamp(0., 1.),
        a: opacity.clamp(0., 1.),
    }
}

/// Pure white in [`Hsla`]
pub const fn white() -> Hsla {
    Hsla {
        h: 0.,
        s: 0.,
        l: 1.,
        a: 1.,
    }
}

/// The color red in [`Hsla`]
pub const fn red() -> Hsla {
    Hsla {
        h: 0.,
        s: 1.,
        l: 0.5,
        a: 1.,
    }
}

/// The color blue in [`Hsla`]
pub const fn blue() -> Hsla {
    Hsla {
        h: 0.6666666667,
        s: 1.,
        l: 0.5,
        a: 1.,
    }
}

/// The color green in [`Hsla`]
pub const fn green() -> Hsla {
    Hsla {
        h: 0.3333333333,
        s: 1.,
        l: 0.25,
        a: 1.,
    }
}

/// The color yellow in [`Hsla`]
pub const fn yellow() -> Hsla {
    Hsla {
        h: 0.1666666667,
        s: 1.,
        l: 0.5,
        a: 1.,
    }
}

impl Hsla {
    /// Converts this HSLA color to an RGBA color.
    pub fn to_rgb(self) -> Rgba {
        self.into()
    }

    /// The color red
    pub const fn red() -> Self {
        red()
    }

    /// The color green
    pub const fn green() -> Self {
        green()
    }

    /// The color blue
    pub const fn blue() -> Self {
        blue()
    }

    /// The color black
    pub const fn black() -> Self {
        black()
    }

    /// The color white
    pub const fn white() -> Self {
        white()
    }

    /// The color transparent black
    pub const fn transparent_black() -> Self {
        transparent_black()
    }

    /// Returns true if the HSLA color is fully transparent, false otherwise.
    pub fn is_transparent(&self) -> bool {
        self.a == 0.0
    }

    /// Returns true if the HSLA color is fully opaque, false otherwise.
    pub fn is_opaque(&self) -> bool {
        self.a == 1.0
    }

    /// Blends `other` on top of `self` based on `other`'s alpha value. The resulting color is a combination of `self`'s and `other`'s colors.
    ///
    /// If `other`'s alpha value is 1.0 or greater, `other` color is fully opaque, thus `other` is returned as the output color.
    /// If `other`'s alpha value is 0.0 or less, `other` color is fully transparent, thus `self` is returned as the output color.
    /// Else, the output color is calculated as a blend of `self` and `other` based on their weighted alpha values.
    ///
    /// Assumptions:
    /// - Alpha values are contained in the range [0, 1], with 1 as fully opaque and 0 as fully transparent.
    /// - The relative contributions of `self` and `other` is based on `self`'s alpha value (`self.a`) and `other`'s  alpha value (`other.a`), `self` contributing `self.a * (1.0 - other.a)` and `other` contributing its own alpha value.
    /// - RGB color components are contained in the range [0, 1].
    /// - If `self` and `other` colors are out of the valid range, the blend operation's output and behavior is undefined.
    pub fn blend(self, other: Hsla) -> Hsla {
        let alpha = other.a;

        if alpha >= 1.0 {
            other
        } else if alpha <= 0.0 {
            self
        } else {
            let converted_self = Rgba::from(self);
            let converted_other = Rgba::from(other);
            let blended_rgb = converted_self.blend(converted_other);
            Hsla::from(blended_rgb)
        }
    }

    /// Returns a new HSLA color with the same hue, and lightness, but with no saturation.
    pub fn grayscale(&self) -> Self {
        Hsla {
            h: self.h,
            s: 0.,
            l: self.l,
            a: self.a,
        }
    }

    /// Fade out the color by a given factor. This factor should be between 0.0 and 1.0.
    /// Where 0.0 will leave the color unchanged, and 1.0 will completely fade out the color.
    pub fn fade_out(&mut self, factor: f32) {
        self.a *= 1.0 - factor.clamp(0., 1.);
    }

    /// Multiplies the alpha value of the color by a given factor
    /// and returns a new HSLA color.
    ///
    /// Useful for transforming colors with dynamic opacity,
    /// like a color from an external source.
    ///
    /// Example:
    /// ```
    /// let color = gpui::red();
    /// let faded_color = color.opacity(0.5);
    /// assert_eq!(faded_color.a, 0.5);
    /// ```
    ///
    /// This will return a red color with half the opacity.
    ///
    /// Example:
    /// ```
    /// use gpui::hsla;
    /// let color = hsla(0.7, 1.0, 0.5, 0.7); // A saturated blue
    /// let faded_color = color.opacity(0.16);
    /// assert!((faded_color.a - 0.112).abs() < 1e-6);
    /// ```
    ///
    /// This will return a blue color with around ~10% opacity,
    /// suitable for an element's hover or selected state.
    ///
    pub fn opacity(&self, factor: f32) -> Self {
        Hsla {
            h: self.h,
            s: self.s,
            l: self.l,
            a: self.a * factor.clamp(0., 1.),
        }
    }

    /// Returns a new HSLA color with the same hue, saturation,
    /// and lightness, but with a new alpha value.
    ///
    /// Example:
    /// ```
    /// let color = gpui::red();
    /// let red_color = color.alpha(0.25);
    /// assert_eq!(red_color.a, 0.25);
    /// ```
    ///
    /// This will return a red color with 25% opacity.
    ///
    /// Example:
    /// ```
    /// use gpui::hsla;
    /// let color = hsla(0.7, 1.0, 0.5, 0.7); // A saturated blue
    /// let faded_color = color.alpha(0.25);
    /// assert_eq!(faded_color.a, 0.25);
    /// ```
    ///
    /// This will return a blue color with 25% opacity.
    pub fn alpha(&self, a: f32) -> Self {
        Hsla {
            h: self.h,
            s: self.s,
            l: self.l,
            a: a.clamp(0., 1.),
        }
    }
}

impl From<Rgba> for Hsla {
    fn from(color: Rgba) -> Self {
        let r = color.r;
        let g = color.g;
        let b = color.b;

        let max = r.max(g.max(b));
        let min = r.min(g.min(b));
        let delta = max - min;

        let l = (max + min) / 2.0;
        let s = if l == 0.0 || l == 1.0 {
            0.0
        } else if l < 0.5 {
            delta / (2.0 * l)
        } else {
            delta / (2.0 - 2.0 * l)
        };

        let h = if delta == 0.0 {
            0.0
        } else if max == r {
            ((g - b) / delta).rem_euclid(6.0) / 6.0
        } else if max == g {
            ((b - r) / delta + 2.0) / 6.0
        } else {
            ((r - g) / delta + 4.0) / 6.0
        };

        Hsla {
            h,
            s,
            l,
            a: color.a,
        }
    }
}

impl JsonSchema for Hsla {
    fn schema_name() -> Cow<'static, str> {
        Rgba::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        Rgba::json_schema(generator)
    }
}

impl Serialize for Hsla {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Rgba::from(*self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Hsla {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Rgba::deserialize(deserializer)?.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub(crate) enum BackgroundTag {
    Solid = 0,
    LinearGradient = 1,
    PatternSlash = 2,
    Checkerboard = 3,
    RadialGradient = 4,
    /// A [`MultiStopGradient`] along a line.
    MultiStopLinearGradient = 5,
    /// A [`MultiStopGradient`] from the center of an ellipse.
    MultiStopRadialGradient = 6,
}

/// A color space for color interpolation.
///
/// References:
/// - <https://developer.mozilla.org/en-US/docs/Web/CSS/color-interpolation-method>
/// - <https://www.w3.org/TR/css-color-4/#typedef-color-space>
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub enum ColorSpace {
    #[default]
    /// The sRGB color space.
    Srgb = 0,
    /// The Oklab color space.
    Oklab = 1,
}

impl Display for ColorSpace {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            ColorSpace::Srgb => write!(f, "sRGB"),
            ColorSpace::Oklab => write!(f, "Oklab"),
        }
    }
}

/// A background color, which can be either a solid color, a gradient or a pattern.
#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(from = "SerializedBackground", into = "SerializedBackground")]
#[repr(C)]
pub struct Background {
    pub(crate) tag: BackgroundTag,
    pub(crate) color_space: ColorSpace,
    /// The color of a solid fill or a pattern. A radial gradient has none and keeps its
    /// [`RadialEllipse`] here instead, and a multi-stop linear gradient keeps the box
    /// that its line spans.
    pub(crate) solid: Hsla,
    pub(crate) gradient_angle_or_pattern_height: f32,
    pub(crate) colors: [LinearColorStop; 2],
    /// Where the scene keeps a multi-stop gradient's stops beyond the second: one more
    /// than the index of the first of them in [`crate::Scene::gradient_stops`], or zero
    /// if there are none. Only set in the background of a scene's primitive.
    pub(crate) gradient_stops: u32,
}

impl std::fmt::Debug for Background {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self.tag {
            BackgroundTag::Solid => write!(f, "Solid({:?})", self.solid),
            BackgroundTag::LinearGradient => write!(
                f,
                "LinearGradient({}, {:?}, {:?})",
                self.gradient_angle_or_pattern_height, self.colors[0], self.colors[1]
            ),
            BackgroundTag::PatternSlash => write!(
                f,
                "PatternSlash({:?}, {})",
                self.solid, self.gradient_angle_or_pattern_height
            ),
            BackgroundTag::Checkerboard => write!(
                f,
                "Checkerboard({:?}, {})",
                self.solid, self.gradient_angle_or_pattern_height
            ),
            BackgroundTag::RadialGradient => write!(
                f,
                "RadialGradient({:?}, {:?}, {:?})",
                RadialEllipse::from_solid(self.solid),
                self.colors[0],
                self.colors[1]
            ),
            BackgroundTag::MultiStopLinearGradient => write!(
                f,
                "MultiStopLinearGradient({}, {:?}, {:?}, {:?})",
                self.gradient_angle_or_pattern_height,
                bounds_from_solid(self.solid),
                self.colors[0],
                self.colors[1]
            ),
            BackgroundTag::MultiStopRadialGradient => write!(
                f,
                "MultiStopRadialGradient({:?}, {:?}, {:?})",
                RadialEllipse::from_solid(self.solid),
                self.colors[0],
                self.colors[1]
            ),
        }
    }
}

/// Stores a multi-stop linear gradient's box in the four floats of [`Background::solid`].
/// Shaders read the origin from `solid.h` and `solid.s`, and the size from `solid.l` and
/// `solid.a`.
fn bounds_into_solid(bounds: Bounds<f32>) -> Hsla {
    let Bounds {
        origin: Point { x, y },
        size: Size { width, height },
    } = bounds;
    Hsla {
        h: x,
        s: y,
        l: width,
        a: height,
    }
}

fn bounds_from_solid(solid: Hsla) -> Bounds<f32> {
    let Hsla { h, s, l, a } = solid;
    Bounds {
        origin: Point { x: h, y: s },
        size: Size {
            width: l,
            height: a,
        },
    }
}

/// Where a radial gradient sits, as fractions of the box it fills.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
struct RadialEllipse {
    center_x: f32,
    center_y: f32,
    radius_x: f32,
    radius_y: f32,
}

impl RadialEllipse {
    /// Stores the ellipse in the four floats of [`Background::solid`], which a radial
    /// gradient doesn't otherwise use, so that quads don't grow. Shaders read the center
    /// from `solid.h` and `solid.s`, and the radii from `solid.l` and `solid.a`.
    fn into_solid(self) -> Hsla {
        let Self {
            center_x,
            center_y,
            radius_x,
            radius_y,
        } = self;
        Hsla {
            h: center_x,
            s: center_y,
            l: radius_x,
            a: radius_y,
        }
    }

    fn from_solid(solid: Hsla) -> Self {
        let Hsla { h, s, l, a } = solid;
        Self {
            center_x: h,
            center_y: s,
            radius_x: l,
            radius_y: a,
        }
    }
}

/// A background color, which can be either a solid color, a gradient or a pattern.
// The serialized form of `Background`. It names a radial gradient's ellipse, which
// would not survive being written as the color whose floats it occupies. The box of a
// multi-stop linear gradient is four such floats too, and is written the same way.
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename = "Background")]
struct SerializedBackground {
    tag: BackgroundTag,
    color_space: ColorSpace,
    solid: Hsla,
    gradient_angle_or_pattern_height: f32,
    colors: [LinearColorStop; 2],
    pad: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ellipse: Option<RadialEllipse>,
}

impl From<Background> for SerializedBackground {
    fn from(background: Background) -> Self {
        let Background {
            tag,
            color_space,
            solid,
            gradient_angle_or_pattern_height,
            colors,
            gradient_stops,
        } = background;
        let (solid, ellipse) = match tag {
            BackgroundTag::RadialGradient
            | BackgroundTag::MultiStopLinearGradient
            | BackgroundTag::MultiStopRadialGradient => {
                (Hsla::default(), Some(RadialEllipse::from_solid(solid)))
            }
            BackgroundTag::Solid
            | BackgroundTag::LinearGradient
            | BackgroundTag::PatternSlash
            | BackgroundTag::Checkerboard => (solid, None),
        };
        Self {
            tag,
            color_space,
            solid,
            gradient_angle_or_pattern_height,
            colors,
            pad: gradient_stops,
            ellipse,
        }
    }
}

impl From<SerializedBackground> for Background {
    fn from(serialized: SerializedBackground) -> Self {
        let SerializedBackground {
            tag,
            color_space,
            solid,
            gradient_angle_or_pattern_height,
            colors,
            pad,
            ellipse,
        } = serialized;
        let solid = match tag {
            BackgroundTag::RadialGradient
            | BackgroundTag::MultiStopLinearGradient
            | BackgroundTag::MultiStopRadialGradient => ellipse.unwrap_or_default().into_solid(),
            BackgroundTag::Solid
            | BackgroundTag::LinearGradient
            | BackgroundTag::PatternSlash
            | BackgroundTag::Checkerboard => solid,
        };
        Self {
            tag,
            color_space,
            solid,
            gradient_angle_or_pattern_height,
            colors,
            gradient_stops: pad,
        }
    }
}

impl PartialEq for Background {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            tag,
            color_space,
            solid,
            gradient_angle_or_pattern_height,
            colors,
            gradient_stops,
        } = self;
        *tag == other.tag
            && *color_space == other.color_space
            && *solid == other.solid
            && canonical_float_bits(*gradient_angle_or_pattern_height)
                == canonical_float_bits(other.gradient_angle_or_pattern_height)
            && *colors == other.colors
            && *gradient_stops == other.gradient_stops
    }
}

impl Eq for Background {}
impl Default for Background {
    fn default() -> Self {
        Self {
            tag: BackgroundTag::Solid,
            solid: Hsla::default(),
            color_space: ColorSpace::default(),
            gradient_angle_or_pattern_height: 0.0,
            colors: [LinearColorStop::default(), LinearColorStop::default()],
            gradient_stops: 0,
        }
    }
}

/// Creates a hash pattern background
pub fn pattern_slash(color: impl Into<Hsla>, width: f32, interval: f32) -> Background {
    let width_scaled = (width * 255.0) as u32;
    let interval_scaled = (interval * 255.0) as u32;
    let height = ((width_scaled * 0xFFFF) + interval_scaled) as f32;

    Background {
        tag: BackgroundTag::PatternSlash,
        solid: color.into(),
        gradient_angle_or_pattern_height: height,
        ..Default::default()
    }
}

/// Creates a checkerboard pattern background
pub fn checkerboard(color: impl Into<Hsla>, size: f32) -> Background {
    Background {
        tag: BackgroundTag::Checkerboard,
        solid: color.into(),
        gradient_angle_or_pattern_height: size,
        ..Default::default()
    }
}

/// Creates a solid background color.
pub fn solid_background(color: impl Into<Hsla>) -> Background {
    Background {
        solid: color.into(),
        ..Default::default()
    }
}

/// Creates a two-stop linear gradient background.
///
/// The `angle` is in degrees, measured clockwise from up (`0.` points up,
/// `90.` points right). The angle does not change with the box's aspect ratio.
/// Stop positions `0.` and `1.` are the ends of the gradient line, which spans
/// the projection of the box onto that line.
///
/// Colors interpolate between the stops and extend unchanged outside them.
/// If `to` is at or before `from`, the color switches from `from` to `to` at
/// `from`'s position.
///
/// <https://developer.mozilla.org/en-US/docs/Web/CSS/gradient/linear-gradient>
pub fn linear_gradient(
    angle: f32,
    from: impl Into<LinearColorStop>,
    to: impl Into<LinearColorStop>,
) -> Background {
    Background {
        tag: BackgroundTag::LinearGradient,
        gradient_angle_or_pattern_height: angle,
        colors: [from.into(), to.into()],
        ..Default::default()
    }
}

/// Creates a two-stop radial gradient background with an elliptical shape.
///
/// `center` and `radii` are fractions of the box being filled: the center is measured
/// from its top left corner, and the radii are fractions of its width and height. A
/// center of `point(0.5, 0.5)` with radii of `size(0.5, 0.5)` is an ellipse that touches
/// all four edges. Stop position `0.` is the center and `1.` is the ellipse.
///
/// Colors interpolate between the stops and extend unchanged outside them. If the
/// second stop is at or before the first, the color switches from the first to the
/// second at the first's position. If either radius is not positive, the whole box
/// takes the second stop's color.
///
/// <https://developer.mozilla.org/en-US/docs/Web/CSS/gradient/radial-gradient>
pub fn radial_gradient(
    center: Point<f32>,
    radii: Size<f32>,
    stops: [LinearColorStop; 2],
) -> Background {
    let ellipse = RadialEllipse {
        center_x: center.x,
        center_y: center.y,
        radius_x: radii.width,
        radius_y: radii.height,
    };
    Background {
        tag: BackgroundTag::RadialGradient,
        solid: ellipse.into_solid(),
        colors: stops,
        ..Default::default()
    }
}

/// A linear or radial gradient background with two or more color stops, made by
/// [`multi_stop_linear_gradient`] or [`multi_stop_radial_gradient`].
///
/// Use it as an element's background, or paint it with
/// [`crate::Window::paint_multi_stop_gradient`]. Colors interpolate between neighboring
/// stops and extend unchanged before the first and after the last. A stop positioned
/// before the one that precedes it moves up to it, and two stops at one position make
/// the color switch there.
///
/// [`linear_gradient`] and [`radial_gradient`] are cheaper to paint, so prefer them for
/// two stops that need nothing else.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MultiStopGradient {
    /// The geometry, color space and first two stops, as a scene's primitive has them.
    pub(crate) background: Background,
    pub(crate) more_stops: Vec<LinearColorStop>,
}

impl MultiStopGradient {
    /// Use specified color space for color interpolation.
    pub fn color_space(mut self, color_space: ColorSpace) -> Self {
        self.background = self.background.color_space(color_space);
        self
    }

    /// Returns whether every stop is transparent.
    pub fn is_transparent(&self) -> bool {
        self.background
            .colors
            .iter()
            .chain(&self.more_stops)
            .all(|stop| stop.color.is_transparent())
    }

    /// The color of the first stop.
    pub(crate) fn first_color(&self) -> Hsla {
        let [first, _] = self.background.colors;
        first.color
    }
}

/// Creates a linear gradient background with two or more color stops.
///
/// The `angle` is in degrees, measured clockwise from up, as in [`linear_gradient`].
/// `bounds` is the box that the gradient line spans, as fractions of the box being
/// filled: its origin is measured from the top left corner, and its size is a fraction
/// of the width and height. Stop positions `0.` and `1.` are the ends of the gradient
/// line, which spans the projection of `bounds` onto that line. An origin of
/// `point(0., 0.)` with a size of `size(1., 1.)` places stops as [`linear_gradient`]
/// does. If the size projects to nothing, the whole box takes the first stop's color.
///
/// The gradient goes through `first_stops` and then `more_stops`, which can be empty.
pub fn multi_stop_linear_gradient(
    angle: f32,
    bounds: Bounds<f32>,
    first_stops: [LinearColorStop; 2],
    more_stops: impl IntoIterator<Item = LinearColorStop>,
) -> MultiStopGradient {
    MultiStopGradient {
        background: Background {
            tag: BackgroundTag::MultiStopLinearGradient,
            solid: bounds_into_solid(bounds),
            gradient_angle_or_pattern_height: angle,
            colors: first_stops,
            ..Default::default()
        },
        more_stops: more_stops.into_iter().collect(),
    }
}

/// Creates a radial gradient background with an elliptical shape and two or more color
/// stops.
///
/// `center` and `radii` are fractions of the box being filled, as in
/// [`radial_gradient`]. Stop position `0.` is the center and `1.` is the ellipse. If
/// either radius is not positive, the whole box takes the last stop's color.
///
/// The gradient goes through `first_stops` and then `more_stops`, which can be empty.
pub fn multi_stop_radial_gradient(
    center: Point<f32>,
    radii: Size<f32>,
    first_stops: [LinearColorStop; 2],
    more_stops: impl IntoIterator<Item = LinearColorStop>,
) -> MultiStopGradient {
    let ellipse = RadialEllipse {
        center_x: center.x,
        center_y: center.y,
        radius_x: radii.width,
        radius_y: radii.height,
    };
    MultiStopGradient {
        background: Background {
            tag: BackgroundTag::MultiStopRadialGradient,
            solid: ellipse.into_solid(),
            colors: first_stops,
            ..Default::default()
        },
        more_stops: more_stops.into_iter().collect(),
    }
}

/// A color stop in a linear or radial gradient.
///
/// <https://developer.mozilla.org/en-US/docs/Web/CSS/gradient/linear-gradient#linear-color-stop>
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub struct LinearColorStop {
    /// The color of the color stop.
    pub color: Hsla,
    /// The percentage of the gradient, in the range 0.0 to 1.0.
    pub percentage: f32,
}

impl PartialEq for LinearColorStop {
    fn eq(&self, other: &Self) -> bool {
        let Self { color, percentage } = self;
        *color == other.color
            && canonical_float_bits(*percentage) == canonical_float_bits(other.percentage)
    }
}

/// Creates a new linear color stop.
///
/// The percentage of the gradient, in the range 0.0 to 1.0.
pub fn linear_color_stop(color: impl Into<Hsla>, percentage: f32) -> LinearColorStop {
    LinearColorStop {
        color: color.into(),
        percentage,
    }
}

impl LinearColorStop {
    /// Returns a new color stop with the same color, but with a modified alpha value.
    pub fn opacity(&self, factor: f32) -> Self {
        Self {
            percentage: self.percentage,
            color: self.color.opacity(factor),
        }
    }
}

impl Background {
    /// Returns the solid color if this is a solid background, None otherwise.
    pub fn as_solid(&self) -> Option<Hsla> {
        if self.tag == BackgroundTag::Solid {
            Some(self.solid)
        } else {
            None
        }
    }

    /// Use specified color space for color interpolation.
    ///
    /// <https://developer.mozilla.org/en-US/docs/Web/CSS/color-interpolation-method>
    pub fn color_space(mut self, color_space: ColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Returns a new background color with the same hue, saturation, and lightness, but with a modified alpha value.
    pub fn opacity(&self, factor: f32) -> Self {
        let mut background = *self;
        match background.tag {
            // `solid` holds the ellipse or the box, not a color.
            BackgroundTag::RadialGradient
            | BackgroundTag::MultiStopLinearGradient
            | BackgroundTag::MultiStopRadialGradient => {}
            BackgroundTag::Solid
            | BackgroundTag::LinearGradient
            | BackgroundTag::PatternSlash
            | BackgroundTag::Checkerboard => {
                background.solid = background.solid.opacity(factor);
            }
        }
        background.colors = [
            self.colors[0].opacity(factor),
            self.colors[1].opacity(factor),
        ];
        background
    }

    /// Returns whether the background color is transparent.
    pub fn is_transparent(&self) -> bool {
        match self.tag {
            BackgroundTag::Solid => self.solid.is_transparent(),
            BackgroundTag::LinearGradient | BackgroundTag::RadialGradient => {
                self.colors.iter().all(|c| c.color.is_transparent())
            }
            // Stops kept by a scene aren't visible from here, so assume they show.
            BackgroundTag::MultiStopLinearGradient | BackgroundTag::MultiStopRadialGradient => {
                self.gradient_stops == 0 && self.colors.iter().all(|c| c.color.is_transparent())
            }
            BackgroundTag::PatternSlash => self.solid.is_transparent(),
            BackgroundTag::Checkerboard => self.solid.is_transparent(),
        }
    }
}

impl From<Hsla> for Background {
    fn from(value: Hsla) -> Self {
        Background {
            tag: BackgroundTag::Solid,
            solid: value,
            ..Default::default()
        }
    }
}

impl From<Rgba> for Background {
    fn from(value: Rgba) -> Self {
        Background {
            tag: BackgroundTag::Solid,
            solid: Hsla::from(value),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_deserialize_three_value_hex_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!("#f09")).unwrap();

        assert_eq!(actual, rgba(0xff0099ff))
    }

    #[test]
    fn test_deserialize_four_value_hex_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!("#f09f")).unwrap();

        assert_eq!(actual, rgba(0xff0099ff))
    }

    #[test]
    fn test_deserialize_six_value_hex_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!("#ff0099")).unwrap();

        assert_eq!(actual, rgba(0xff0099ff))
    }

    #[test]
    fn test_deserialize_eight_value_hex_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!("#ff0099ff")).unwrap();

        assert_eq!(actual, rgba(0xff0099ff))
    }

    #[test]
    fn test_deserialize_eight_value_hex_with_padding_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!(" #f5f5f5ff   ")).unwrap();

        assert_eq!(actual, rgba(0xf5f5f5ff))
    }

    #[test]
    fn test_deserialize_eight_value_hex_with_mixed_case_to_rgba() {
        let actual: Rgba = serde_json::from_value(json!("#DeAdbEeF")).unwrap();

        assert_eq!(actual, rgba(0xdeadbeef))
    }

    #[test]
    fn test_hex_round_trips_through_hsla() {
        for hex in [0x3b82f6ff, 0x000001ff, 0xf5f5f5ff, 0x12345678] {
            assert_eq!(u32::from(Rgba::from(Hsla::from(rgba(hex)))), hex);
        }
    }

    #[test]
    fn test_hex_saturates_out_of_range_channels() {
        let color = Rgba {
            r: 1.5,
            g: -0.5,
            b: 0.0,
            a: 1.0,
        };
        assert_eq!(u32::from(color), 0xff0000ff);
    }

    #[test]
    fn test_premultiply_rounds_to_nearest() {
        for (mut pixel, expected) in [
            ([10, 20, 30, 255], [10, 20, 30, 255]),
            // A channel of 1 at half alpha is 128/255, which has to round up.
            ([200, 100, 1, 128], [100, 50, 1, 128]),
            ([255, 255, 255, 1], [1, 1, 1, 1]),
            ([255, 255, 255, 0], [0, 0, 0, 0]),
        ] {
            premultiply(&mut pixel);
            assert_eq!(pixel, expected);
        }
    }

    #[test]
    fn test_unpremultiply_keeps_white() {
        for alpha in 1..=u8::MAX {
            let mut pixel = [alpha; 4];
            unpremultiply(&mut pixel);
            assert_eq!(pixel, [u8::MAX, u8::MAX, u8::MAX, alpha]);
        }
    }

    #[test]
    fn test_background_solid() {
        let color = Hsla::from(rgba(0xff0099ff));
        let mut background = Background::from(color);
        assert_eq!(background.tag, BackgroundTag::Solid);
        assert_eq!(background.solid, color);

        assert_eq!(background.opacity(0.5).solid, color.opacity(0.5));
        assert!(!background.is_transparent());
        background.solid = hsla(0.0, 0.0, 0.0, 0.0);
        assert!(background.is_transparent());
    }

    #[test]
    fn test_background_linear_gradient() {
        let from = linear_color_stop(rgba(0xff0099ff), 0.0);
        let to = linear_color_stop(rgba(0x00ff99ff), 1.0);
        let background = linear_gradient(90.0, from, to);
        assert_eq!(background.tag, BackgroundTag::LinearGradient);
        assert_eq!(background.colors[0], from);
        assert_eq!(background.colors[1], to);

        assert_eq!(background.opacity(0.5).colors[0], from.opacity(0.5));
        assert_eq!(background.opacity(0.5).colors[1], to.opacity(0.5));
        assert!(!background.is_transparent());
        assert!(background.opacity(0.0).is_transparent());
    }

    #[test]
    fn test_background_radial_gradient() {
        let from = linear_color_stop(rgba(0xff0099ff), 0.0);
        let to = linear_color_stop(rgba(0x00ff99ff), 1.0);
        let background = radial_gradient(
            crate::point(0.25, 0.75),
            crate::size(0.5, 2.0),
            [from, to],
        );
        assert_eq!(background.tag, BackgroundTag::RadialGradient);
        assert_eq!(background.colors, [from, to]);
        assert_eq!(background.as_solid(), None);

        // Opacity fades the stops and leaves the ellipse, even where a color's alpha
        // would be clamped.
        let faded = background.opacity(0.5);
        assert_eq!(faded.colors, [from.opacity(0.5), to.opacity(0.5)]);
        assert_eq!(faded.solid, background.solid);
        assert!(!background.is_transparent());
        assert!(background.opacity(0.0).is_transparent());
    }

    #[test]
    fn test_background_radial_gradient_serialization_keeps_the_ellipse() {
        // Values outside the range of a color channel, which a color would clamp.
        let background = radial_gradient(
            crate::point(-0.25, 1.5),
            crate::size(0.75, 2.0),
            [
                linear_color_stop(rgba(0xff0000ff), 0.0),
                linear_color_stop(rgba(0x0000ffff), 1.0),
            ],
        )
        .color_space(ColorSpace::Oklab);
        let value = serde_json::to_value(background).unwrap();
        let restored: Background = serde_json::from_value(value).unwrap();
        assert_eq!(restored, background);

        let solid = serde_json::to_value(solid_background(rgba(0xff0000ff))).unwrap();
        assert_eq!(solid.get("ellipse"), None);
    }

    #[test]
    fn test_multi_stop_gradient() {
        let stop = |alpha, percentage| linear_color_stop(hsla(0., 1., 0.5, alpha), percentage);
        let bounds = Bounds {
            origin: crate::point(-0.25, 0.5),
            size: crate::size(2.0, 0.5),
        };
        let linear =
            multi_stop_linear_gradient(45.0, bounds, [stop(0., 0.), stop(0., 0.5)], [stop(1., 1.)]);
        // A stop beyond the second counts, though the first two are transparent.
        assert!(!linear.is_transparent());
        assert!(
            multi_stop_linear_gradient(45.0, bounds, [stop(0., 0.), stop(0., 0.5)], [])
                .is_transparent()
        );
        assert_eq!(bounds_from_solid(linear.background.solid), bounds);
        // Opacity fades colors and leaves the box.
        assert_eq!(linear.background.opacity(0.5).solid, linear.background.solid);
        assert_eq!(linear.background.as_solid(), None);

        let radial = multi_stop_radial_gradient(
            crate::point(-0.25, 1.5),
            crate::size(0.75, 2.0),
            [stop(1., 0.), stop(1., 0.5)],
            [stop(1., 1.)],
        )
        .color_space(ColorSpace::Oklab);
        for gradient in [linear, radial] {
            let value = serde_json::to_value(&gradient).unwrap();
            let restored: MultiStopGradient = serde_json::from_value(value).unwrap();
            assert_eq!(restored, gradient);
        }
    }

    #[test]
    fn test_rgba_alpha() {
        let color = Rgba {
            r: 0.2,
            g: 0.6,
            b: 1.0,
            a: 0.8,
        };

        assert_eq!(color.alpha(0.25).a, 0.25);
        assert_eq!(color.alpha(1.5).a, 1.0);
    }

    #[test]
    fn test_rgba_opacity() {
        let color = Rgba {
            r: 0.2,
            g: 0.6,
            b: 1.0,
            a: 0.8,
        };
        assert!((color.opacity(0.5).a - 0.4).abs() < 1e-6);
        assert_eq!(color.opacity(2.0).a, 0.8);
    }
}
