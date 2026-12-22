//! Draws the overlay: a pixel font and load graphs. No Win32 here.
//!
//! Everything is laid out in units: a unit is one pixel of the font, a square
//! of `unit` screen pixels.

use crate::text::{COLUMNS, Line, TEMP_COLUMNS};

/// Readings in a graph, one unit wide each.
pub const SAMPLES: usize = 48;

const GLYPH_W: usize = 5;
const GLYPH_H: usize = 7;
const ADVANCE: usize = GLYPH_W + 1;
const ROW_PITCH: usize = 15;
/// Taller than the text by one unit above and below.
const GRAPH_H: usize = GLYPH_H + 2;
const GRAPH_X: usize = MARGIN + COLUMNS * ADVANCE + 6;
/// Room for the outline around graphs, which stick out the furthest.
const MARGIN: usize = 2;

const WIDTH: usize = GRAPH_X + SAMPLES + 1;
const HEIGHT: usize = 2 * MARGIN + 2 * ROW_PITCH + GLYPH_H;

const OUTLINE: u32 = 0xFF00_0000;
const GRAPH_BACK: u32 = 0xB000_0000;
const GRAPH_BAR: u32 = 0xFF4F_C3F7;

/// Recent loads in whole percent, newest last. `None` leaves a gap.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Graph([Option<u8>; SAMPLES]);

impl Graph {
    pub const EMPTY: Self = Self([None; SAMPLES]);

    pub fn push(&mut self, load: Option<f32>) {
        self.0.copy_within(1.., 0);
        self.0[SAMPLES - 1] = load.map(|l| l.round().clamp(0.0, 100.0) as u8);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub line: Line,
    pub graph: Graph,
}

/// Width and height in screen pixels.
pub fn size(unit: usize) -> (usize, usize) {
    (WIDTH * unit, HEIGHT * unit)
}

/// Fills `out`, `size(unit)` pixels of premultiplied 0xAARRGGBB.
pub fn draw(rows: &[Row; 3], unit: usize, out: &mut [u32]) {
    out.fill(0);
    let mut fill = |x: usize, y: usize, w: usize, h: usize, color: u32| {
        for line in out.chunks_exact_mut(WIDTH * unit).skip(y).take(h) {
            line[x..x + w].fill(color);
        }
    };
    for (r, row) in rows.iter().enumerate() {
        let top = MARGIN + r * ROW_PITCH;
        // All outlines go first, so that none covers a neighbouring glyph.
        for outline in [true, false] {
            for (i, c) in row.line.text.chars().enumerate() {
                let color = if TEMP_COLUMNS.contains(&i) { 0xFF00_0000 | row.line.level.color() } else { 0xFFFF_FFFF };
                for (y, bits) in glyph(c).into_iter().enumerate() {
                    for x in (0..GLYPH_W).filter(|x| bits >> (GLYPH_W - 1 - x) & 1 != 0) {
                        let (x, y) = ((MARGIN + i * ADVANCE + x) * unit, (top + y) * unit);
                        if outline {
                            fill(x - unit, y - unit, 3 * unit, 3 * unit, OUTLINE);
                        } else {
                            fill(x, y, unit, unit, color);
                        }
                    }
                }
            }
        }

        let (left, top, height) = (GRAPH_X * unit, (top - 1) * unit, GRAPH_H * unit);
        fill(left - unit, top - unit, (SAMPLES + 2) * unit, height + 2 * unit, OUTLINE);
        fill(left, top, SAMPLES * unit, height, GRAPH_BACK);
        for (i, load) in row.graph.0.iter().enumerate() {
            if let Some(load) = load {
                // At least a hairline: an idle device differs from a missing reading.
                let bar = (*load as usize * height).div_ceil(100).max(1);
                fill(left + i * unit, top + height - bar, unit, bar, GRAPH_BAR);
            }
        }
    }
}

/// Rows from the top; the leftmost pixel is the highest of five bits.
fn glyph(c: char) -> [u8; GLYPH_H] {
    match c {
        '0' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b00100, 0b00100, 0b00100],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        '%' => [0b11000, 0b11001, 0b00010, 0b00100, 0b01000, 0b10011, 0b00011],
        '°' => [0b01100, 0b10010, 0b10010, 0b01100, 0, 0, 0],
        '—' => [0, 0, 0, 0b11111, 0, 0, 0],
        _ => [0; GLYPH_H],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text;
    use crate::types::{Reading, Snapshot};

    fn rows(load: Option<f32>) -> [Row; 3] {
        let r = Reading { temp: Some(100.0), load };
        let mut graph = Graph::EMPTY;
        graph.push(load);
        text::lines(&Snapshot { cpu: r, gpu: r, ram: r }).map(|line| Row { line, graph })
    }

    fn picture(load: Option<f32>, unit: usize) -> Vec<u32> {
        let (w, h) = size(unit);
        let mut out = vec![0; w * h];
        draw(&rows(load), unit, &mut out);
        out
    }

    #[test]
    fn every_character_shown_has_its_own_glyph() {
        let all: Vec<_> = "0123456789ACGMPRU%°—".chars().map(glyph).collect();
        for (i, g) in all.iter().enumerate() {
            assert!(*g != [0; GLYPH_H] && !all[..i].contains(g));
        }
        for line in rows(None).iter().chain(&rows(Some(42.0))) {
            assert!(line.line.text.chars().all(|c| c == ' ' || glyph(c) != [0; GLYPH_H]));
        }
    }

    #[test]
    fn text_is_outlined_on_every_side() {
        for unit in 1..=8 {
            let out = picture(Some(100.0), unit);
            let w = size(unit).0;
            let text = (GRAPH_X - 1) * unit;
            for (i, _) in out.iter().enumerate().filter(|(i, p)| i % w < text && **p & 0xFF_FFFF != 0) {
                assert!([i - w, i + w, i - 1, i + 1].iter().all(|&n| out[n] >> 24 == 0xFF), "unit {unit}");
            }
        }
    }

    #[test]
    fn bars_are_as_tall_as_the_load() {
        for (load, want) in [(None, 0), (Some(0.0), 1), (Some(1.0), 1), (Some(50.0), 14), (Some(100.0), 27), (Some(250.0), 27)] {
            let bars = picture(load, 3).iter().filter(|p| **p == GRAPH_BAR).count();
            assert_eq!(bars, 3 * 3 * want, "{load:?}");
        }
    }

    #[test]
    fn graph_scrolls() {
        let mut g = Graph::EMPTY;
        (0..SAMPLES + 2).for_each(|i| g.push(Some(i as f32)));
        assert_eq!((g.0[0], g.0[SAMPLES - 1]), (Some(2), Some(SAMPLES as u8 + 1)));
    }
}
