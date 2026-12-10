// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Magenta stripes, not black: black is indistinguishable from a dark room or a capped lens, and
// magenta is the established "invalid" colour in video tooling.
// A 5x7 bitmap font: a rasterizer crate would be a dependency taken on for a failure path.
// Uppercase only; names are upcased before drawing.

use bytes::Bytes;

const MAGENTA: [u8; 3] = [0xC0, 0x00, 0xC0];
const DARK: [u8; 3] = [0x20, 0x00, 0x28];
const BAND: [u8; 3] = [0x0A, 0x00, 0x0C];
const TEXT: [u8; 3] = [0xFF, 0xFF, 0xFF];

const STRIPE: usize = 8;

const GLYPH_W: usize = 5;
const GLYPH_H: usize = 7;
const ADVANCE: usize = GLYPH_W + 1;

type Glyph = [u8; GLYPH_H];

const UNKNOWN: Glyph = [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04];

fn glyph(c: char) -> Glyph {
    match c {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ' ' => [0x00; GLYPH_H],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        _ => UNKNOWN,
    }
}

/// Longer names are truncated, so one cannot push the label off both edges.
const MAX_NAME: usize = 20;

/// Always `width * height * 3` bytes. Text that does not fit is skipped, not clipped.
#[doc(hidden)]
pub fn render(width: u32, height: u32, track_name: &str) -> Bytes {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![0u8; w * h * 3];
    if w == 0 || h == 0 {
        return Bytes::from(buf);
    }

    for y in 0..h {
        for x in 0..w {
            let c = if ((x + y) / STRIPE).is_multiple_of(2) { MAGENTA } else { DARK };
            let i = (y * w + x) * 3;
            buf[i..i + 3].copy_from_slice(&c);
        }
    }

    // ~120px of width per 20 columns of text is the smallest readable on a teleop grid tile.
    let scale = (w / 120).max(1);
    let mut name: String = track_name.to_uppercase();
    if name.chars().count() > MAX_NAME {
        name = name.chars().take(MAX_NAME - 1).collect::<String>() + ".";
    }
    let lines = ["NO SIGNAL", name.as_str()];

    let line_h = GLYPH_H * scale;
    let gap = scale * 3;
    let text_h = line_h * lines.len() + gap;
    let pad = scale * 4;
    if text_h + pad * 2 > h {
        // No room for a legible label; stripes alone still read as synthetic.
        return Bytes::from(buf);
    }

    let band_top = (h - (text_h + pad * 2)) / 2;
    let band_bot = band_top + text_h + pad * 2;
    for y in band_top..band_bot {
        for x in 0..w {
            let i = (y * w + x) * 3;
            buf[i..i + 3].copy_from_slice(&BAND);
        }
    }

    for (l, line) in lines.into_iter().enumerate() {
        let text_w = line.chars().count() * ADVANCE * scale;
        if text_w > w {
            continue;
        }
        let (ox, oy) = ((w - text_w) / 2, band_top + pad + l * (line_h + gap));
        for (n, ch) in line.chars().enumerate() {
            let gx = ox + n * ADVANCE * scale;
            for (row, bits) in glyph(ch).iter().enumerate() {
                // Bit 4 is the leftmost column.
                for col in (0..GLYPH_W).filter(|col| bits & (1 << (GLYPH_W - 1 - col)) != 0) {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = gx + col * scale + sx;
                            let py = oy + row * scale + sy;
                            if px < w && py < h {
                                let i = (py * w + px) * 3;
                                buf[i..i + 3].copy_from_slice(&TEXT);
                            }
                        }
                    }
                }
            }
        }
    }

    Bytes::from(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(buf: &[u8], w: usize, x: usize, y: usize) -> [u8; 3] {
        let i = (y * w + x) * 3;
        [buf[i], buf[i + 1], buf[i + 2]]
    }

    #[test]
    fn output_is_always_rgb24_sized() {
        let long = "a-very-long-track-name-that-keeps-going/…";
        for (w, h, name) in [
            (640u32, 480u32, "cam1"),
            (1, 1, "cam1"),
            (2, 2, "cam1"),
            (17, 33, "cam1"),
            (320, 240, "cam1"),
            (320, 240, long),
        ] {
            let b = render(w, h, name);
            assert_eq!(b.len(), (w as usize) * (h as usize) * 3, "{w}x{h} {name}");
        }
    }

    #[test]
    fn zero_geometry_is_empty_not_a_panic() {
        assert!(render(0, 0, "cam1").is_empty());
        assert!(render(0, 10, "cam1").is_empty());
    }

    #[test]
    fn is_visibly_not_a_dark_frame() {
        let w = 320usize;
        let b = render(320, 240, "cam1");
        let has_magenta = (0..240).any(|y| (0..w).any(|x| px(&b, w, x, y) == MAGENTA));
        assert!(has_magenta, "placeholder must be obviously synthetic");
        assert!(b.iter().any(|&v| v > 0x80), "must not read as near-black");
    }

    #[test]
    fn a_label_is_drawn_only_when_there_is_room() {
        for (w, h, labelled) in [(640usize, 480usize, true), (2, 2, false)] {
            let b = render(w as u32, h as u32, "wrist");
            let white = (0..h).any(|y| (0..w).any(|x| px(&b, w, x, y) == TEXT));
            assert_eq!(white, labelled, "{w}x{h}");
        }
    }

    #[test]
    fn render_is_deterministic() {
        assert_eq!(render(64, 64, "cam1"), render(64, 64, "cam1"));
        assert_ne!(render(64, 64, "cam1"), render(64, 64, "cam2"));
    }
}
