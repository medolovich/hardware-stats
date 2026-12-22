//! What the overlay says.

use crate::types::{Reading, Snapshot};

/// Characters in a line, and the ones that take the temperature's colour.
pub const COLUMNS: usize = 13;
pub const TEMP_COLUMNS: std::ops::Range<usize> = 4..8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Level {
    Normal,
    Warm,
    Hot,
}

impl Level {
    /// 0xRRGGBB
    pub fn color(self) -> u32 {
        match self {
            Self::Normal => 0xFFFFFF,
            Self::Warm => 0xFFC02E,
            Self::Hot => 0xFF5548,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub level: Level,
}

impl Line {
    fn new(name: &str, reading: Reading, warm: i32, hot: i32) -> Self {
        let temp = reading.temp.map(|t| t.round() as i32);
        let cell = |v: Option<i32>, unit| v.map_or("  — ".into(), |v| format!("{v:>3}{unit}"));
        Self {
            text: format!("{name} {} {}", cell(temp, '°'), cell(reading.load.map(|l| l.round() as i32), '%')),
            // Judged on the rounded value, so the colour always agrees with the number.
            level: match temp {
                Some(t) if t >= hot => Level::Hot,
                Some(t) if t >= warm => Level::Warm,
                _ => Level::Normal,
            },
        }
    }
}

pub fn lines(s: &Snapshot) -> [Line; 3] {
    [Line::new("GPU", s.gpu, 75, 85), Line::new("CPU", s.cpu, 80, 90), Line::new("RAM", s.ram, 55, 65)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(temp: Option<f32>, load: Option<f32>) -> Line {
        Line::new("CPU", Reading { temp, load }, 80, 90)
    }

    #[test]
    fn formats_fixed_width() {
        for (temp, load, want) in [
            (Some(54.4), Some(11.6), "CPU  54°  12%"),
            (Some(100.0), Some(100.0), "CPU 100° 100%"),
            (Some(7.0), Some(0.0), "CPU   7°   0%"),
            (None, Some(12.0), "CPU   —   12%"),
            (None, None, "CPU   —    — "),
        ] {
            let got = line(temp, load).text;
            assert_eq!(got, want);
            assert_eq!(got.chars().count(), COLUMNS);
        }
        let text: Vec<char> = line(Some(100.0), None).text.chars().collect();
        assert_eq!(String::from_iter(&text[TEMP_COLUMNS]), "100°");
    }

    #[test]
    fn thresholds_follow_the_shown_number() {
        let level = |t| line(Some(t), None).level;
        assert_eq!(level(79.4), Level::Normal);
        assert_eq!(level(79.5), Level::Warm);
        assert_eq!(level(89.4), Level::Warm);
        assert_eq!(level(90.0), Level::Hot);
        assert_eq!(line(None, Some(100.0)).level, Level::Normal);

        let all = |t| {
            let r = Reading { temp: Some(t), load: None };
            lines(&Snapshot { cpu: r, gpu: r, ram: r }).map(|l| l.level)
        };
        assert_eq!(all(55.0), [Level::Normal, Level::Normal, Level::Warm]);
        assert_eq!(all(75.0), [Level::Warm, Level::Normal, Level::Hot]);
        assert_eq!(all(85.0), [Level::Hot, Level::Warm, Level::Hot]);
    }
}
