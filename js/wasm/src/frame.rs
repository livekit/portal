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

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use livekit_portal_core::FramePayload;
use livekit_portal_core::types::{Source, VideoFrameData};

/// A frame the core buffers and matches. WebRTC frames stay in the browser
/// as `VideoFrame`s and the core only holds their handle; placeholders are
/// rendered here, so the core holds their pixels.
#[derive(Clone)]
pub enum WebFrame {
    Pixels(VideoFrameData),
    Handle(FrameHandle),
}

#[derive(Clone)]
pub struct FrameHandle {
    pub frame: Rc<BrowserFrame>,
    pub source: Source,
}

/// Handles of browser frames the core holds no copy of any more, for the driver to close.
pub type Released = Rc<RefCell<Vec<u32>>>;

/// A browser `VideoFrame` the driver holds as `id`; dropping the core's last copy releases it.
pub struct BrowserFrame {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub released: Released,
}

impl Drop for BrowserFrame {
    fn drop(&mut self) {
        self.released.borrow_mut().push(self.id);
    }
}

impl FramePayload for WebFrame {
    fn timestamp_us(&self) -> u64 {
        match self {
            WebFrame::Pixels(f) => f.timestamp_us,
            WebFrame::Handle(h) => h.frame.timestamp_us,
        }
    }

    fn source(&self) -> Source {
        match self {
            WebFrame::Pixels(f) => f.source,
            WebFrame::Handle(h) => h.source,
        }
    }

    fn set_source(&mut self, source: Source) {
        match self {
            WebFrame::Pixels(f) => f.source = source,
            WebFrame::Handle(h) => h.source = source,
        }
    }

    /// A handle counts as the RGB24 frame it decodes to.
    fn size_bytes(&self) -> usize {
        match self {
            WebFrame::Pixels(f) => f.size_bytes(),
            WebFrame::Handle(h) => h.frame.width as usize * h.frame.height as usize * 3,
        }
    }

    /// A handle's stand-in is rendered pixels: there is no browser frame to point at.
    fn placeholder(&self, track_name: &str, cached: Option<&Self>) -> Self {
        let cached = match cached {
            Some(WebFrame::Pixels(c)) => Some(c),
            _ => None,
        };
        let placeholder = match self {
            WebFrame::Pixels(f) => f.placeholder(track_name, cached),
            WebFrame::Handle(h) => {
                let shape = VideoFrameData {
                    width: h.frame.width,
                    height: h.frame.height,
                    pixels: Bytes::new().into(),
                    timestamp_us: h.frame.timestamp_us,
                    source: h.source,
                };
                shape.placeholder(track_name, cached)
            }
        };
        WebFrame::Pixels(placeholder)
    }

    fn blank(track_name: &str, width: u32, height: u32) -> Self {
        WebFrame::Pixels(VideoFrameData::blank(track_name, width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(id: u32, released: &Released) -> WebFrame {
        let frame =
            BrowserFrame { id, width: 8, height: 6, timestamp_us: 42, released: released.clone() };
        WebFrame::Handle(FrameHandle { frame: Rc::new(frame), source: Source::Live })
    }

    #[test]
    fn handle_placeholder_is_rendered_at_the_handle_size() {
        let WebFrame::Pixels(p) = handle(7, &Released::default()).placeholder("cam", None) else {
            panic!("expected pixels");
        };
        assert_eq!((p.width, p.height, p.timestamp_us), (8, 6, 42));
        assert_eq!(p.source, Source::Omitted);
        assert_eq!(p.pixels.rgb_len(), 8 * 6 * 3);
    }

    #[test]
    fn a_handle_is_released_with_its_last_copy() {
        let released = Released::default();
        let frame = handle(7, &released);
        let copy = frame.clone();
        drop(frame);
        assert!(released.borrow().is_empty());
        drop(copy);
        assert_eq!(*released.borrow(), [7]);
    }
}
