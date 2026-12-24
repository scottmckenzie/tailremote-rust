#[derive(Clone, Debug, PartialEq)]
pub enum InputMessage {
    MouseMove {
        x: u16,
        y: u16,
        seq: u32,
    },
    MouseButton {
        button: u8,
        down: bool,
        x: u16,
        y: u16,
        seq: u32,
    },
}

/// Parses a datagram from the browser. Unknown or malformed input is `None`.
pub fn parse_input(data: &[u8]) -> Option<InputMessage> {
    let u16_at = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
    match (*data.first()?, data.len()) {
        (1, 10) => Some(InputMessage::MouseMove {
            x: u16_at(2),
            y: u16_at(4),
            seq: u32_at(6),
        }),
        (tag @ (2 | 3), 11) if data[2] < 5 => Some(InputMessage::MouseButton {
            button: data[2],
            down: tag == 2,
            x: u16_at(3),
            y: u16_at(5),
            seq: u32_at(7),
        }),
        _ => None,
    }
}

/// Drops moves that arrive late. Sequence 0 is always accepted.
#[derive(Default)]
pub struct MoveOrder {
    last: Option<u32>,
}

impl MoveOrder {
    fn newer(&self, seq: u32) -> bool {
        // Wrapping difference, so ordering survives passing u32::MAX.
        self.last.is_none_or(|l| (seq.wrapping_sub(l) as i32) > 0)
    }

    pub fn accept(&mut self, seq: u32) -> bool {
        if seq == 0 {
            return true;
        }
        if self.newer(seq) {
            self.last = Some(seq);
            true
        } else {
            false
        }
    }

    /// A button event ends the older moves still in flight.
    pub fn saw_button(&mut self, seq: u32) {
        self.accept(seq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mv(x: u16, y: u16, seq: u32) -> Vec<u8> {
        let mut v = vec![1, 0x05];
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v.extend(seq.to_le_bytes());
        v
    }

    fn btn(tag: u8, button: u8, x: u16, y: u16, seq: u32) -> Vec<u8> {
        let mut v = vec![tag, 0x03, button];
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v.extend(seq.to_le_bytes());
        v
    }

    #[test]
    fn parses_move() {
        assert_eq!(
            parse_input(&mv(0x1234, 0xABCD, 0x0102_0304)),
            Some(InputMessage::MouseMove {
                x: 0x1234,
                y: 0xABCD,
                seq: 0x0102_0304
            })
        );
    }

    #[test]
    fn parses_buttons() {
        for (tag, down) in [(2, true), (3, false)] {
            for button in 0..5 {
                assert_eq!(
                    parse_input(&btn(tag, button, 7, 9, 0xAABB_CCDD)),
                    Some(InputMessage::MouseButton {
                        button,
                        down,
                        x: 7,
                        y: 9,
                        seq: 0xAABB_CCDD
                    })
                );
            }
            assert_eq!(parse_input(&btn(tag, 5, 7, 9, 1)), None);
            assert_eq!(parse_input(&btn(tag, 255, 7, 9, 1)), None);
        }
    }

    #[test]
    fn rejects_bad_lengths_and_tags() {
        assert_eq!(parse_input(&[]), None);
        for good in [mv(1, 2, 3), btn(2, 0, 1, 2, 3), btn(3, 0, 1, 2, 3)] {
            let mut short = good.clone();
            short.pop();
            let mut long = good.clone();
            long.push(0);
            assert_eq!(parse_input(&short), None);
            assert_eq!(parse_input(&long), None);
        }
        for tag in [0u8, 4, 0x40, 0xFF] {
            for len in [1, 10, 11] {
                let mut v = vec![0; len];
                v[0] = tag;
                assert_eq!(parse_input(&v), None, "tag {tag} len {len}");
            }
        }
        // A button tag with a move's length, and the reverse.
        let mut v = mv(1, 2, 3);
        v[0] = 2;
        assert_eq!(parse_input(&v), None);
        let mut v = btn(2, 0, 1, 2, 3);
        v[0] = 1;
        assert_eq!(parse_input(&v), None);
    }

    #[test]
    fn move_order() {
        let mut o = MoveOrder::default();
        assert!(o.accept(10));
        assert!(!o.accept(10));
        assert!(!o.accept(9));
        assert!(o.accept(11));
    }

    #[test]
    fn move_order_wraps() {
        let mut o = MoveOrder::default();
        assert!(o.accept(0xFFFF_FFFF));
        assert!(o.accept(1));
        assert!(!o.accept(0xFFFF_FFFF));
    }

    #[test]
    fn move_order_zero_and_button() {
        let mut o = MoveOrder::default();
        assert!(o.accept(10));
        assert!(o.accept(0));
        assert!(!o.accept(10), "zero must not reset the stored value");
        o.saw_button(20);
        assert!(!o.accept(15));
        assert!(o.accept(21));
        o.saw_button(5);
        assert!(!o.accept(20), "a stale button must not move the value back");
    }
}
