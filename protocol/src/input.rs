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
