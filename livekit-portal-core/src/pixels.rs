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

use std::fmt;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;

use crate::error::{PortalError, PortalResult};

/// Pixels as the IO layer decoded them, read as packed RGB24 on demand.
pub trait PixelSource: Send + Sync {
    /// What it holds in memory.
    fn size_bytes(&self) -> usize;

    /// Of the packed RGB24 it converts to: `W*H*3`.
    fn rgb_len(&self) -> usize;

    /// Writes packed RGB24 into `out`, which is exactly `rgb_len()` bytes.
    fn write_rgb(&self, out: &mut [u8]);
}

/// A frame's pixels, cheap to clone. Decoded pixels are converted to RGB24 when first read with
/// `rgb`, and kept.
#[derive(Clone)]
pub struct Pixels(Arc<Inner>);

enum Inner {
    Rgb(Bytes),
    Decoded { source: Box<dyn PixelSource>, rgb: OnceLock<Bytes> },
}

impl Pixels {
    pub fn decoded(source: impl PixelSource + 'static) -> Self {
        Self(Arc::new(Inner::Decoded { source: Box::new(source), rgb: OnceLock::new() }))
    }

    /// Packed RGB24, converted on the first call.
    pub fn rgb(&self) -> &Bytes {
        match &*self.0 {
            Inner::Rgb(rgb) => rgb,
            Inner::Decoded { source, rgb } => rgb.get_or_init(|| {
                let mut buf = vec![0u8; source.rgb_len()];
                source.write_rgb(&mut buf);
                Bytes::from(buf)
            }),
        }
    }

    /// Packed RGB24 into `out`, which must be `rgb_len()` bytes. Converts straight into `out`
    /// unless `rgb` already did.
    pub fn write_rgb(&self, out: &mut [u8]) -> PortalResult<()> {
        let expected = self.rgb_len();
        if out.len() != expected {
            return Err(PortalError::WrongFrameSize { expected, got: out.len() });
        }
        match &*self.0 {
            Inner::Rgb(rgb) => out.copy_from_slice(rgb),
            Inner::Decoded { rgb, .. } if rgb.get().is_some() => out.copy_from_slice(self.rgb()),
            Inner::Decoded { source, .. } => source.write_rgb(out),
        }
        Ok(())
    }

    pub fn rgb_len(&self) -> usize {
        match &*self.0 {
            Inner::Rgb(rgb) => rgb.len(),
            Inner::Decoded { source, .. } => source.rgb_len(),
        }
    }

    /// What it holds in memory now: the decoded pixels, and their RGB24 once read.
    pub fn size_bytes(&self) -> usize {
        match &*self.0 {
            Inner::Rgb(rgb) => rgb.len(),
            Inner::Decoded { source, rgb } => source.size_bytes() + rgb.get().map_or(0, Bytes::len),
        }
    }

    /// Whether `other` is a clone of these pixels.
    pub fn ptr_eq(&self, other: &Pixels) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Already packed RGB24.
impl From<Bytes> for Pixels {
    fn from(rgb: Bytes) -> Self {
        Self(Arc::new(Inner::Rgb(rgb)))
    }
}

impl fmt::Debug for Pixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &*self.0 {
            Inner::Rgb(_) => "rgb",
            Inner::Decoded { .. } => "decoded",
        };
        write!(f, "Pixels({kind}, {} B)", self.size_bytes())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// Two pixels whose RGB is all 7s, holding 2 bytes; counts its conversions.
    #[derive(Clone, Default)]
    struct Counted(Arc<AtomicUsize>);

    impl PixelSource for Counted {
        fn size_bytes(&self) -> usize {
            2
        }

        fn rgb_len(&self) -> usize {
            6
        }

        fn write_rgb(&self, out: &mut [u8]) {
            self.0.fetch_add(1, Ordering::Relaxed);
            out.fill(7);
        }
    }

    #[test]
    fn decoded_pixels_convert_once_however_they_are_read() {
        let counted = Counted::default();
        let pixels = Pixels::decoded(counted.clone());
        assert_eq!(pixels.size_bytes(), 2);

        // Before `rgb`, each write converts into the caller's buffer and caches nothing.
        let mut out = [0u8; 6];
        pixels.write_rgb(&mut out).unwrap();
        assert_eq!((out, counted.0.load(Ordering::Relaxed)), ([7; 6], 1));
        assert_eq!(pixels.size_bytes(), 2);

        let copy = pixels.clone();
        assert_eq!(copy.rgb().as_ref(), [7; 6]);
        assert_eq!(pixels.rgb().as_ref(), [7; 6]);
        let mut again = [0u8; 6];
        pixels.write_rgb(&mut again).unwrap();
        assert_eq!((again, counted.0.load(Ordering::Relaxed)), ([7; 6], 2));
        assert_eq!(pixels.size_bytes(), 2 + 6);
    }

    #[test]
    fn write_rgb_refuses_a_buffer_of_another_size() {
        let cases = [Pixels::decoded(Counted::default()), Pixels::from(Bytes::from(vec![1; 6]))];
        for pixels in cases {
            let err = pixels.write_rgb(&mut [0u8; 5]).unwrap_err();
            assert!(matches!(err, PortalError::WrongFrameSize { expected: 6, got: 5 }), "{err}");
        }
    }

    #[test]
    fn rgb_pixels_are_held_as_given() {
        let pixels = Pixels::from(Bytes::from(vec![1, 2, 3]));
        let mut out = [0u8; 3];
        pixels.write_rgb(&mut out).unwrap();
        assert_eq!(
            (out, pixels.size_bytes(), pixels.rgb().as_ref()),
            ([1, 2, 3], 3, &[1, 2, 3][..])
        );
    }
}
