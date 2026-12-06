//! The device input vocabulary for `hapx ui click|doubleclick|longclick|
//! swipe|fling|drag|dircfling|text`.
//!
//! The argument builders are pure translations of already-parsed scalars into
//! the `uitest uiInput` protocol; they do not know clap, a device, a `Context`
//! or the command layer. The injection seam lives in
//! [`device`](super::device), which runs every action through the silent
//! channel because the device acknowledgement (`No Error`) is neither a result
//! nor, on success, a diagnostic.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// The numeric `dircFling` direction the device expects.
pub(crate) fn direction_argument(direction: Direction) -> &'static str {
    match direction {
        Direction::Up => "0",
        Direction::Down => "1",
        Direction::Left => "2",
        Direction::Right => "3",
    }
}

/// A gesture after clap translation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Gesture {
    pub(crate) x1: i32,
    pub(crate) y1: i32,
    pub(crate) x2: i32,
    pub(crate) y2: i32,
    pub(crate) speed: Option<u32>,
}

pub(crate) fn point_args(action: &str, x: i32, y: i32) -> Vec<String> {
    vec![
        "uitest".into(),
        "uiInput".into(),
        action.into(),
        x.to_string(),
        y.to_string(),
    ]
}

pub(crate) fn gesture_args(action: &str, gesture: &Gesture) -> Vec<String> {
    let mut values = vec![
        "uitest".into(),
        "uiInput".into(),
        action.into(),
        gesture.x1.to_string(),
        gesture.y1.to_string(),
        gesture.x2.to_string(),
        gesture.y2.to_string(),
    ];
    if let Some(speed) = gesture.speed {
        values.push(speed.to_string());
    }
    values
}

pub(crate) fn text_at_args(x: i32, y: i32, text: String) -> Vec<String> {
    vec![
        "uitest".into(),
        "uiInput".into(),
        "inputText".into(),
        x.to_string(),
        y.to_string(),
        text,
    ]
}

pub(crate) fn text_args(text: String) -> Vec<String> {
    vec!["uitest".into(), "uiInput".into(), "text".into(), text]
}

#[cfg(test)]
mod tests {
    use super::{
        Direction, Gesture, direction_argument, gesture_args, point_args, text_args, text_at_args,
    };

    fn gesture(x1: i32, y1: i32, x2: i32, y2: i32, speed: Option<u32>) -> Gesture {
        Gesture {
            x1,
            y1,
            x2,
            y2,
            speed,
        }
    }

    #[test]
    fn input_argument_builders_preserve_coordinates_speed_text_and_direction() {
        assert_eq!(
            point_args("doubleClick", -10, 20),
            ["uitest", "uiInput", "doubleClick", "-10", "20"]
        );
        assert_eq!(
            gesture_args("swipe", &gesture(1, 2, 30, 40, Some(800))),
            ["uitest", "uiInput", "swipe", "1", "2", "30", "40", "800"]
        );
        assert_eq!(
            gesture_args("swipe", &gesture(1, 2, 30, 40, None)),
            ["uitest", "uiInput", "swipe", "1", "2", "30", "40"]
        );
        assert_eq!(
            text_at_args(4, 5, "hello world".to_owned()),
            ["uitest", "uiInput", "inputText", "4", "5", "hello world"]
        );
        assert_eq!(
            text_args("hello world".to_owned()),
            ["uitest", "uiInput", "text", "hello world"]
        );
        assert_eq!(direction_argument(Direction::Up), "0");
        assert_eq!(direction_argument(Direction::Down), "1");
        assert_eq!(direction_argument(Direction::Left), "2");
        assert_eq!(direction_argument(Direction::Right), "3");
    }
}
