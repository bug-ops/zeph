// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Validated floats for configuration fields that are not confined to the unit interval.
//!
//! [`Fraction`](crate::Fraction) covers values inside the unit interval. Weights, rates, days,
//! temperatures and cumulative scores are unbounded above; [`NonNegative`] encodes "finite and
//! `>= 0`" in the type so readers never re-validate. [`FiniteF32`] is for the values that are
//! negative by design, such as a cosine score floor.
//!
//! Like `Fraction` they have no `Default`: each field supplies its own named constant.

use std::borrow::Cow;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::fraction::UnitFloat;

/// A value rejected by [`NonNegative::new`] or by deserialization.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("value {value} must be a finite number >= 0.0")]
pub struct NonNegativeError {
    /// The rejected value, widened to `f64`.
    pub value: f64,
}

/// A string rejected by `NonNegative::from_str`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParseNonNegativeError {
    /// The text is not a floating-point number.
    #[error("not a number: {0}")]
    NotANumber(#[from] std::num::ParseFloatError),
    /// The number is negative or not finite.
    #[error(transparent)]
    OutOfRange(#[from] NonNegativeError),
}

/// A finite float guaranteed to be `>= 0.0`.
///
/// Construct with [`NonNegative::new`] (runtime values), [`NonNegative::literal`]
/// (compile-time constants) or by deserializing; read with [`NonNegative::get`].
///
/// # Examples
///
/// ```
/// use zeph_config::{NonNegativeF32, NonNegativeF64};
///
/// assert_eq!(NonNegativeF64::new(2.5).unwrap().get(), 2.5);
/// assert!(NonNegativeF32::new(-0.1).is_err());
/// assert!(NonNegativeF64::new(f64::NAN).is_err());
///
/// const THRESHOLD: NonNegativeF32 = NonNegativeF32::literal(0.8);
/// assert_eq!(THRESHOLD.get(), 0.8);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct NonNegative<F: UnitFloat = f64>(F);

/// A finite `f32` that is `>= 0.0`.
pub type NonNegativeF32 = NonNegative<f32>;
/// A finite `f64` that is `>= 0.0`.
pub type NonNegativeF64 = NonNegative<f64>;

impl<F: UnitFloat> NonNegative<F> {
    /// Wraps `value` when it is finite and `>= 0.0`.
    ///
    /// # Errors
    ///
    /// Returns [`NonNegativeError`] for `NaN`, infinite or negative input.
    pub fn new(value: F) -> Result<Self, NonNegativeError> {
        if value.is_finite() && value >= F::ZERO {
            Ok(Self(value))
        } else {
            Err(NonNegativeError {
                value: value.to_f64(),
            })
        }
    }

    /// The wrapped value, guaranteed finite and `>= 0.0`.
    #[must_use]
    pub const fn get(self) -> F {
        self.0
    }
}

macro_rules! impl_non_negative_literal {
    ($t:ty) => {
        impl NonNegative<$t> {
            /// Compile-time constructor for named constants; an invalid literal fails the build
            /// when evaluated in a `const` item.
            ///
            /// # Panics
            ///
            /// Panics (at compile time in `const` contexts) when `value` is `NaN`, infinite or
            /// negative.
            #[must_use]
            pub const fn literal(value: $t) -> Self {
                assert!(
                    value.is_finite() && value >= 0.0,
                    "non-negative literal out of range"
                );
                Self(value)
            }
        }
    };
}
impl_non_negative_literal!(f32);
impl_non_negative_literal!(f64);

impl<F: UnitFloat> std::fmt::Display for NonNegative<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl<F: UnitFloat> std::str::FromStr for NonNegative<F> {
    type Err = ParseNonNegativeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s.trim().parse::<F>()?)?)
    }
}

impl<F: UnitFloat> Serialize for NonNegative<F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, F: UnitFloat> Deserialize<'de> for NonNegative<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(F::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl<F: UnitFloat> schemars::JsonSchema for NonNegative<F> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("NonNegative")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = schemars::json_schema!({ "type": "number" });
        schema.insert("minimum".to_owned(), 0.0.into());
        schema
    }
}

/// A value rejected by [`FiniteF32::new`] or by deserialization.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("value {value} must be a finite number")]
pub struct FiniteError {
    /// The rejected value, widened to `f64`.
    pub value: f64,
}

/// A finite `f32` of either sign, for settings that are negative by design.
///
/// # Examples
///
/// ```
/// use zeph_config::FiniteF32;
///
/// assert_eq!(FiniteF32::new(-1.0).unwrap().get(), -1.0);
/// assert!(FiniteF32::new(f32::INFINITY).is_err());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct FiniteF32(f32);

impl FiniteF32 {
    /// Wraps `value` when it is finite.
    ///
    /// # Errors
    ///
    /// Returns [`FiniteError`] for `NaN` or infinite input.
    pub fn new(value: f32) -> Result<Self, FiniteError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(FiniteError {
                value: f64::from(value),
            })
        }
    }

    /// Compile-time constructor for named constants.
    ///
    /// # Panics
    ///
    /// Panics (at compile time in `const` contexts) when `value` is `NaN` or infinite.
    #[must_use]
    pub const fn literal(value: f32) -> Self {
        assert!(value.is_finite(), "finite literal out of range");
        Self(value)
    }

    /// The wrapped value, guaranteed finite.
    #[must_use]
    pub const fn get(self) -> f32 {
        self.0
    }
}

impl std::fmt::Display for FiniteF32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for FiniteF32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FiniteF32 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(f32::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

impl schemars::JsonSchema for FiniteF32 {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("FiniteF32")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({ "type": "number" })
    }
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema as _;

    use super::*;

    #[derive(Deserialize)]
    struct Wrap {
        v: NonNegativeF64,
    }

    fn parse(v: &str) -> Result<f64, toml::de::Error> {
        toml::from_str::<Wrap>(&format!("v = {v}")).map(|w| w.v.get())
    }

    #[test]
    fn accepts_zero_integers_and_values_above_one() {
        assert!(parse("0.0").is_ok());
        assert!(parse("3.5").is_ok());
        assert!(parse("2").is_ok());
    }

    #[test]
    fn rejects_negative_and_non_finite() {
        for bad in ["-0.1", "nan", "inf", "-inf"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn f32_width_rejects_values_that_overflow_to_infinity() {
        #[derive(Deserialize)]
        struct Narrow {
            #[expect(dead_code, reason = "only the deserialization result is asserted")]
            v: NonNegativeF32,
        }
        assert!(toml::from_str::<Narrow>("v = 1e39").is_err());
    }

    #[test]
    fn finite_accepts_negative_and_rejects_non_finite() {
        assert_eq!(
            "-1.0".parse::<f32>().map(FiniteF32::new).ok(),
            Some(Ok(FiniteF32(-1.0)))
        );
        assert!(FiniteF32::new(f32::NAN).is_err());
    }

    #[test]
    fn from_str_parses_and_validates() {
        assert_eq!("2.5".parse::<NonNegativeF32>().unwrap(), NonNegative(2.5));
        assert!("-1".parse::<NonNegativeF32>().is_err());
        assert!("abc".parse::<NonNegativeF32>().is_err());
    }

    #[test]
    fn round_trips_through_json() {
        let v = NonNegativeF64::new(2.25).unwrap();
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(json, "2.25");
        assert_eq!(serde_json::from_str::<NonNegativeF64>(&json).unwrap(), v);
    }

    #[test]
    fn schema_has_minimum_only() {
        let mut generator = schemars::SchemaGenerator::default();
        let schema = serde_json::to_value(NonNegativeF64::json_schema(&mut generator)).unwrap();
        assert_eq!(schema["type"], "number");
        assert_eq!(schema["minimum"], 0.0);
        assert!(schema.get("maximum").is_none());
    }
}
