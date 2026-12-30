#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Accent {
    Red,
    Green,
    White,
    #[default]
    Purple,
}

impl Accent {
    pub const ALL: [Self; 4] = [Self::Red, Self::Green, Self::White, Self::Purple];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Green => "Green",
            Self::White => "White",
            Self::Purple => "Purple",
        }
    }

    pub const fn channels(self) -> [u8; 3] {
        match self {
            Self::Red => [255, 88, 112],
            Self::Green => [77, 225, 135],
            Self::White => [243, 248, 255],
            Self::Purple => [185, 137, 255],
        }
    }

    pub fn gdi(self, intensity: f32) -> u32 {
        let [red, green, blue] = self
            .channels()
            .map(|c| (f32::from(c) * intensity).clamp(0.0, 255.0) as u32);
        red | green << 8 | blue << 16
    }
}
