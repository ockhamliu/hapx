//! The single bounds decoder for the UI layout model.
//!
//! `uitest dumpLayout` reports a node's bounds as `[x1,y1][x2,y2]`. The layout
//! projection (`hapx ui layout`) and the click target (`hapx ui click --id`)
//! both decode through this type, so one node has one bounds fact instead of
//! the previous regex/`i32`/`i64` copies. Components are decoded as `i64`;
//! only the device input projection narrows the midpoint to `i32`.

use std::{fmt, sync::LazyLock};

use regex::Regex;
use serde::{Serialize, Serializer};

/// The numeric fields of a bounds value, in `x1, y1, x2, y2` order.
static FIELDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-?\d+").expect("the bounds pattern is valid"));

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Bounds {
    x1: i64,
    y1: i64,
    x2: i64,
    y2: i64,
}

impl Bounds {
    /// Decode the first four integers of a device bounds string.
    ///
    /// The decoder is deliberately the only pattern: a value that does not
    /// yield four integers is not a bounds value. Trailing numbers after the
    /// fourth are ignored, matching both consumers' previous behaviour.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let values = FIELDS
            .find_iter(value)
            .take(4)
            .filter_map(|field| field.as_str().parse::<i64>().ok())
            .collect::<Vec<_>>();
        match values.as_slice() {
            [x1, y1, x2, y2] => Some(Self {
                x1: *x1,
                y1: *y1,
                x2: *x2,
                y2: *y2,
            }),
            _ => None,
        }
    }

    /// The bounds' midpoint, computed with the same rounding the click
    /// projection always used: `(first + second + 1) / 2` per axis.
    pub(crate) fn center(self) -> (i64, i64) {
        ((self.x1 + self.x2 + 1) / 2, (self.y1 + self.y2 + 1) / 2)
    }

    pub(crate) fn fields(self) -> [i64; 4] {
        [self.x1, self.y1, self.x2, self.y2]
    }
}

impl fmt::Display for Bounds {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "[{},{},{},{}]",
            self.x1, self.y1, self.x2, self.y2
        )
    }
}

/// The layout JSON projection keeps its historical tuple shape.
impl Serialize for Bounds {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields().serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Bounds;

    #[test]
    fn bounds_decode_the_first_four_signed_integers() {
        let bounds = Bounds::parse("[-1,2][9,12]").unwrap();
        assert_eq!(bounds.fields(), [-1, 2, 9, 12]);
        assert_eq!(serde_json::to_value(bounds).unwrap(), json!([-1, 2, 9, 12]));
        assert_eq!(bounds.to_string(), "[-1,2,9,12]");
    }

    #[test]
    fn bounds_reject_missing_incomplete_and_non_numeric_values() {
        assert_eq!(Bounds::parse("[1,2]"), None);
        // The decoder reads numbers, not bracket syntax: four numbers are a
        // bounds value even without a closing bracket.
        assert_eq!(Bounds::parse("[1,2,3,4").unwrap().fields(), [1, 2, 3, 4]);
        assert_eq!(Bounds::parse("[1,2,3]"), None);
        assert_eq!(Bounds::parse(""), None);
        assert_eq!(Bounds::parse("no numbers here"), None);
        // The fourth field must decode as an integer; a number too large for
        // i64 is dropped like any other unparsable field.
        assert_eq!(Bounds::parse("[0,0,1,184467440737095516160]"), None);
        // Extra trailing numbers do not invalidate the first four.
        assert_eq!(
            Bounds::parse("[1,2][3,4][5,6]").unwrap().fields(),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn bounds_center_rounds_up_half_a_pixel_on_both_axes() {
        assert_eq!(Bounds::parse("[0,1][9,10]").unwrap().center(), (5, 6));
        assert_eq!(Bounds::parse("[-10,-5][0,5]").unwrap().center(), (-4, 0));
        assert_eq!(
            Bounds::parse("[10,20][300,80]").unwrap().center(),
            (155, 50)
        );
        // Axis-aligned single points stay on their coordinate.
        assert_eq!(Bounds::parse("[7,7][7,7]").unwrap().center(), (7, 7));
    }
}
