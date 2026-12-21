/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;
use std::ptr;
use std::sync::{Arc, Mutex};

use glib::translate::{ToGlibPtr, from_glib_full};
use gstreamer::ClockTime;
use gstreamer::prelude::*;
use gstreamer_mse::{
    MediaSource, MediaSourceEOSError, MseSrc, SourceBuffer, SourceBufferAppendMode,
};
use servo_media_player::{
    MediaSourceBackend, MediaSourceEndError, MediaSourceError, SourceBufferBackend,
    SourceBufferMode, SourceBufferUpdate, UpdateCallback,
};

/// GStreamer's MSE objects must be kept alive independently of the URI source
/// element, which is owned by the playback pipeline.
#[derive(Clone)]
pub struct GStreamerMediaSource {
    native: MediaSource,
    // None lets the backend infer the duration from initialisation segments.
    // Some(None) represents a duration explicitly set to positive infinity.
    declared_duration: Arc<Mutex<Option<Option<ClockTime>>>>,
}

impl GStreamerMediaSource {
    pub fn new() -> Result<Self, glib::BoolError> {
        if gstreamer::ElementFactory::find("msesrc").is_none() {
            return Err(glib::bool_error!("The GStreamer MSE plugin is unavailable"));
        }
        let native = MediaSource::new();
        let declared_duration = Arc::new(Mutex::new(None));
        let duration = Arc::downgrade(&declared_duration);
        native.connect_duration_notify(move |source| {
            let Some(duration) = duration.upgrade() else {
                return;
            };
            let expected = *duration.lock().unwrap();
            // GStreamer also estimates duration from individual SourceBuffers.
            // Preserve the duration the application set for the presentation.
            if let Some(expected) = expected && source.duration() != expected {
                let _ = source.set_duration(expected);
            }
        });
        Ok(Self {
            native,
            declared_duration,
        })
    }

    pub fn attach(&self, element: &gstreamer::Element) -> Result<(), glib::BoolError> {
        let source = element
            .downcast_ref::<MseSrc>()
            .ok_or_else(|| glib::bool_error!("Expected a GStreamer MSE source"))?;
        self.native.attach(source);
        Ok(())
    }

    pub fn detach(&self) {
        self.declared_duration.lock().unwrap().take();
        if self.native.ready_state() != gstreamer_mse::MediaSourceReadyState::Closed {
            self.native.detach();
        }
    }
}

impl MediaSourceBackend for GStreamerMediaSource {
    fn buffered(&self) -> Vec<Range<f64>> {
        let buffers = self.native.active_source_buffers();
        let ranges = (0..buffers.length()).filter_map(|index| {
            buffers
                .index(index)
                .and_then(|buffer| buffered(&buffer).ok())
        });
        ranges
            .reduce(|left, right| {
                let mut intersection = Vec::new();
                for a in &left {
                    for b in &right {
                        let start = a.start.max(b.start);
                        let end = a.end.min(b.end);
                        if start < end {
                            intersection.push(start..end);
                        }
                    }
                }
                intersection
            })
            .unwrap_or_default()
    }

    fn add_buffer(
        &self,
        media_type: &str,
    ) -> Result<Arc<dyn SourceBufferBackend>, MediaSourceError> {
        if media_type.contains('\0') {
            return Err(MediaSourceError::NotSupported);
        }
        let buffer = self.native.add_source_buffer(media_type).map_err(media_error)?;
        Ok(Arc::new(GStreamerSourceBuffer::new(buffer)))
    }

    fn remove_buffer(&self, buffer: &dyn SourceBufferBackend) -> Result<(), MediaSourceError> {
        let buffer = (buffer as &dyn std::any::Any)
            .downcast_ref::<GStreamerSourceBuffer>()
            .ok_or(MediaSourceError::NotFound)?;
        self.native
            .remove_source_buffer(&buffer.buffer)
            .map_err(media_error)
    }

    fn is_active_buffer(&self, buffer: &dyn SourceBufferBackend) -> bool {
        let Some(buffer) = (buffer as &dyn std::any::Any).downcast_ref::<GStreamerSourceBuffer>()
        else {
            return false;
        };
        let active = self.native.active_source_buffers();
        (0..active.length()).any(|index| active.index(index).as_ref() == Some(&buffer.buffer))
    }

    fn end(&self, error: Option<MediaSourceEndError>) -> Result<(), MediaSourceError> {
        let reason = match error {
            None => MediaSourceEOSError::None,
            Some(MediaSourceEndError::Network) => MediaSourceEOSError::Network,
            Some(MediaSourceEndError::Decode) => MediaSourceEOSError::Decode,
        };
        let declared = self.declared_duration.lock().unwrap().take();
        if let Err(error) = self.native.end_of_stream(reason) {
            *self.declared_duration.lock().unwrap() = declared;
            return Err(media_error(error));
        }
        Ok(())
    }

    fn detach(&self) {
        GStreamerMediaSource::detach(self);
    }

    fn duration(&self) -> Option<f64> {
        if let Some(duration) = *self.declared_duration.lock().unwrap() {
            return Some(duration.map_or(f64::INFINITY, ClockTime::seconds_f64));
        }
        self.native
            .duration()
            .filter(|duration| *duration != ClockTime::ZERO)
            .map(ClockTime::seconds_f64)
    }

    fn set_duration(&self, seconds: f64) -> Result<(), MediaSourceError> {
        let duration = clock_time(seconds)?;
        let previous = self.declared_duration.lock().unwrap().replace(duration);
        if let Err(error) = self.native.set_duration(duration) {
            *self.declared_duration.lock().unwrap() = previous;
            return Err(media_error(error));
        }
        Ok(())
    }
}

struct PendingUpdate {
    callback: UpdateCallback,
    outcome: SourceBufferUpdate,
}

struct GStreamerSourceBuffer {
    buffer: SourceBuffer,
    pending: Arc<Mutex<Option<PendingUpdate>>>,
}

impl GStreamerSourceBuffer {
    fn new(buffer: SourceBuffer) -> Self {
        let pending = Arc::new(Mutex::new(None::<PendingUpdate>));
        let abort = Arc::downgrade(&pending);
        buffer.connect_on_abort(move |_| {
            if let Some(pending) = abort.upgrade()
                && let Some(pending) = pending.lock().unwrap().as_mut()
            {
                pending.outcome = SourceBufferUpdate::Aborted;
            }
        });
        let error = Arc::downgrade(&pending);
        buffer.connect_on_error(move |_| {
            if let Some(pending) = error.upgrade()
                && let Some(pending) = pending.lock().unwrap().as_mut()
            {
                pending.outcome = SourceBufferUpdate::Failed;
            }
        });
        let ended = Arc::downgrade(&pending);
        buffer.connect_on_update_end(move |_| {
            let Some(pending) = ended.upgrade() else {
                return;
            };
            let done = pending.lock().unwrap().take();
            if let Some(done) = done {
                (done.callback)(done.outcome);
            }
        });
        Self { buffer, pending }
    }

    fn update(
        &self,
        callback: UpdateCallback,
        operation: impl FnOnce() -> Result<(), glib::Error>,
    ) -> Result<(), MediaSourceError> {
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.is_some() {
                return Err(MediaSourceError::InvalidState);
            }
            *pending = Some(PendingUpdate {
                callback,
                outcome: SourceBufferUpdate::Completed,
            });
        }
        if let Err(error) = operation() {
            self.pending.lock().unwrap().take();
            return Err(media_error(error));
        }
        Ok(())
    }
}

impl SourceBufferBackend for GStreamerSourceBuffer {
    fn buffered(&self) -> Result<Vec<Range<f64>>, MediaSourceError> {
        buffered(&self.buffer).map_err(media_error)
    }

    fn mode(&self) -> SourceBufferMode {
        match self.buffer.append_mode() {
            SourceBufferAppendMode::Sequence => SourceBufferMode::Sequence,
            _ => SourceBufferMode::Segments,
        }
    }

    fn set_mode(&self, mode: SourceBufferMode) -> Result<(), MediaSourceError> {
        let mode = match mode {
            SourceBufferMode::Segments => SourceBufferAppendMode::Segments,
            SourceBufferMode::Sequence => SourceBufferAppendMode::Sequence,
        };
        self.buffer.set_append_mode(mode).map_err(media_error)
    }

    fn timestamp_offset(&self) -> f64 {
        self.buffer
            .timestamp_offset()
            .map_or(0.0, |offset| offset.nseconds() as i64 as f64 / 1e9)
    }

    fn set_timestamp_offset(&self, seconds: f64) -> Result<(), MediaSourceError> {
        let nanos = seconds * 1e9;
        if !(i64::MIN as f64..i64::MAX as f64).contains(&nanos) {
            return Err(MediaSourceError::Type);
        }
        // The native timestamp offset uses signed nanoseconds carried in a
        // GstClockTime. Its all-ones sentinel is indistinguishable from -1 ns.
        let nanos = nanos.round() as i64;
        let time = if nanos == -1 {
            None
        } else {
            Some(ClockTime::from_nseconds(nanos as u64))
        };
        self.buffer.set_timestamp_offset(time).map_err(media_error)
    }

    fn append_window_start(&self) -> f64 {
        self.buffer
            .append_window_start()
            .map_or(0.0, ClockTime::seconds_f64)
    }

    fn set_append_window_start(&self, seconds: f64) -> Result<(), MediaSourceError> {
        self.buffer
            .set_append_window_start(clock_time(seconds)?)
            .map_err(media_error)
    }

    fn append_window_end(&self) -> f64 {
        self.buffer
            .append_window_end()
            .map_or(f64::INFINITY, ClockTime::seconds_f64)
    }

    fn set_append_window_end(&self, seconds: f64) -> Result<(), MediaSourceError> {
        self.buffer
            .set_append_window_end(clock_time(seconds)?)
            .map_err(media_error)
    }

    fn append(&self, bytes: Vec<u8>, callback: UpdateCallback) -> Result<(), MediaSourceError> {
        self.update(callback, || append(&self.buffer, bytes))
    }

    fn remove(
        &self,
        start: f64,
        end: f64,
        callback: UpdateCallback,
    ) -> Result<(), MediaSourceError> {
        let start = clock_time(start)?;
        let end = clock_time(end)?;
        self.update(callback, || self.buffer.remove(start, end))
    }

    fn abort(&self) -> Result<(), MediaSourceError> {
        self.buffer.abort().map_err(media_error)
    }

    fn cancel_update_callback(&self) {
        let _ = self.pending.lock().unwrap().take();
    }
}

fn media_error(error: glib::Error) -> MediaSourceError {
    use gstreamer_mse::MediaSourceError as GstError;

    match error.kind::<GstError>() {
        Some(GstError::Type) => MediaSourceError::Type,
        Some(GstError::NotSupported) => MediaSourceError::NotSupported,
        Some(GstError::NotFound) => MediaSourceError::NotFound,
        Some(GstError::QuotaExceeded) => MediaSourceError::QuotaExceeded,
        _ => MediaSourceError::InvalidState,
    }
}

fn clock_time(seconds: f64) -> Result<Option<ClockTime>, MediaSourceError> {
    if seconds == f64::INFINITY {
        return Ok(None);
    }
    let duration =
        std::time::Duration::try_from_secs_f64(seconds).map_err(|_| MediaSourceError::Type)?;
    ClockTime::try_from(duration)
        .map(Some)
        .map_err(|_| MediaSourceError::Type)
}

pub fn append(buffer: &SourceBuffer, bytes: Vec<u8>) -> Result<(), glib::Error> {
    buffer.append_buffer(gstreamer::Buffer::from_mut_slice(bytes))
}

/// The generated Rust bindings do not expose the GArray returned by GStreamer.
pub fn buffered(buffer: &SourceBuffer) -> Result<Vec<Range<f64>>, glib::Error> {
    let mut error = ptr::null_mut();
    // SAFETY: buffer remains alive during this call. Both returned references
    // have transfer-full ownership according to the GStreamer API.
    let ranges = unsafe {
        gstreamer_mse_sys::gst_source_buffer_get_buffered(buffer.to_glib_none().0, &mut error)
    };
    if !error.is_null() {
        if !ranges.is_null() {
            // SAFETY: ranges is owned by the caller.
            unsafe { glib_sys::g_array_unref(ranges) };
        }
        return Err(unsafe { from_glib_full(error) });
    }
    if ranges.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: GStreamer returns an array of GstMediaSourceRange values.
    // Read them while holding the array's reference, including the empty case.
    let result = unsafe {
        let array = &*ranges;
        let mut result = Vec::with_capacity(array.len as usize);
        for index in 0..array.len as usize {
            let range = &*array
                .data
                .cast::<gstreamer_mse_sys::GstMediaSourceRange>()
                .add(index);
            if range.start != u64::MAX && range.end != u64::MAX {
                let start = ClockTime::from_nseconds(range.start);
                let end = ClockTime::from_nseconds(range.end);
                result.push(start.seconds_f64()..end.seconds_f64());
            }
        }
        glib_sys::g_array_unref(ranges);
        result
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_for_update(receiver: mpsc::Receiver<SourceBufferUpdate>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(outcome) = receiver.try_recv() {
                assert_eq!(outcome, SourceBufferUpdate::Completed);
                return;
            }
            while glib::MainContext::default().iteration(false) {}
            thread::sleep(Duration::from_millis(10));
        }
        panic!("The SourceBuffer did not finish updating");
    }

    #[test]
    fn appends_and_reports_buffered_aac_fragments() {
        gstreamer::init().unwrap();
        let bytes = include_bytes!("../../../../tests/wpt/tests/media-source/mp4/test-a-1s.mp4");
        let first_fragment = bytes.windows(4).position(|field| field == b"moof").unwrap() - 4;

        let source = GStreamerMediaSource::new().unwrap();
        let output = gstreamer_app::AppSink::builder()
            .caps(&gstreamer::Caps::builder("audio/x-raw").build())
            .sync(false)
            .build();
        let pipeline = gstreamer::ElementFactory::make("playbin3")
            .property("uri", "mse://")
            .property("audio-sink", &output)
            .build()
            .unwrap();
        let (attached, attachment) = mpsc::channel();
        let source_for_pipeline = source.clone();
        pipeline.connect("source-setup", false, move |args| {
            let input = args[1].get::<gstreamer::Element>().unwrap();
            let _ = attached.send(source_for_pipeline.attach(&input));
            None
        });
        pipeline.set_state(gstreamer::State::Playing).unwrap();
        attachment.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let buffer = source
            .add_buffer(r#"audio/mp4; codecs="mp4a.40.2""#)
            .unwrap();
        source.set_duration(12.0).unwrap();

        let (sender, receiver) = mpsc::channel();
        buffer
            .append(
                bytes[..first_fragment].to_vec(),
                Box::new(move |outcome| {
                    let _ = sender.send(outcome);
                }),
            )
            .unwrap();
        wait_for_update(receiver);
        assert!(buffer.buffered().unwrap().is_empty());
        assert_eq!(source.duration(), Some(12.0));
        assert_eq!(source.native.duration(), Some(ClockTime::from_seconds(12)));

        let (sender, receiver) = mpsc::channel();
        buffer
            .append(
                bytes[first_fragment..].to_vec(),
                Box::new(move |outcome| {
                    let _ = sender.send(outcome);
                }),
            )
            .unwrap();
        wait_for_update(receiver);
        let deadline = Instant::now() + Duration::from_secs(5);
        let ranges = loop {
            let ranges = buffer.buffered().unwrap();
            if !ranges.is_empty() || Instant::now() >= deadline {
                break ranges;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            ranges.iter().any(|range| range.end - range.start > 0.5),
            "{ranges:?}"
        );
        assert_eq!(source.native.duration(), Some(ClockTime::from_seconds(12)));

        let deadline = Instant::now() + Duration::from_secs(8);
        let sample = loop {
            let sample = output.try_pull_sample(ClockTime::from_mseconds(100));
            if sample.is_some() || Instant::now() >= deadline {
                break sample;
            }
            thread::sleep(Duration::from_millis(10));
        };
        if sample.is_none() &&
            let Some(bus) = pipeline.bus() &&
            let Some(message) = bus.pop_filtered(&[gstreamer::MessageType::Error]) &&
            let gstreamer::MessageView::Error(error) = message.view()
        {
            eprintln!("GStreamer playback error: {} ({:?})", error.error(), error.debug());
        }
        source.end(None).unwrap();
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert!(
            sample
                .and_then(|sample| sample.buffer_owned())
                .is_some_and(|b| b.size() > 0)
        );
        source.detach();
    }
}
