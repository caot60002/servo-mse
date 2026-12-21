/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::buffer_source::get_buffer_source_copy;
use script_bindings::reflector::reflect_dom_object;
use servo_media::player::{
    MediaSourceError, SourceBufferBackend, SourceBufferMode, SourceBufferUpdate, UpdateCallback,
};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::eventtarget::EventTarget;
use crate::dom::mediasource::{MediaSource, dom_error};
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};

#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,
    owner: Dom<MediaSource>,
    #[no_trace]
    #[ignore_malloc_size_of = "Native media backend"]
    backend: Arc<dyn SourceBufferBackend>,
    updating: Cell<bool>,
    removed: Cell<bool>,
    generation: Cell<u64>,
}

impl SourceBuffer {
    pub(crate) fn new(
        cx: &mut JSContext,
        owner: &MediaSource,
        backend: Arc<dyn SourceBufferBackend>,
    ) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                owner: Dom::from_ref(owner),
                backend,
                updating: Cell::new(false),
                removed: Cell::new(false),
                generation: Cell::new(0),
            }),
            &*owner.global(),
        )
    }

    pub(crate) fn backend(&self) -> &dyn SourceBufferBackend {
        self.backend.as_ref()
    }

    pub(crate) fn updating(&self) -> bool {
        self.updating.get()
    }

    pub(crate) fn mark_removed(&self) {
        if self.removed.replace(true) {
            return;
        }
        self.backend.cancel_update_callback();
        self.updating.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    fn update(
        &self,
        operation: impl FnOnce(UpdateCallback) -> Result<(), MediaSourceError>,
    ) -> ErrorResult {
        self.require_idle()?;
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.updating.set(true);
        let source = self
            .global()
            .task_manager()
            .media_element_task_source()
            .to_sendable();
        let start = Trusted::new(self);
        source.queue(task!(source_buffer_start: move |cx| {
            let start = start.root();
            if start.generation.get() == generation {
                start.upcast::<EventTarget>().fire_event(cx, Atom::from("updatestart"));
            }
        }));
        let end = Trusted::new(self);
        if let Err(error) = operation(Box::new(move |outcome| {
            source.queue(task!(source_buffer_end: move |cx| {
                let end = end.root();
                if end.generation.get() != generation {
                    return;
                }
                end.updating.set(false);
                let event = match outcome {
                    SourceBufferUpdate::Completed => {
                        end.owner.buffer_updated(&end);
                        "update"
                    },
                    SourceBufferUpdate::Aborted => "abort",
                    SourceBufferUpdate::Failed => "error",
                };
                let target = end.upcast::<EventTarget>();
                target.fire_event(cx, Atom::from(event));
                target.fire_event(cx, Atom::from("updateend"));
            }));
        })) {
            self.generation.set(generation.wrapping_add(1));
            self.updating.set(false);
            return Err(dom_error(error));
        }
        self.owner.open();
        Ok(())
    }

    fn require_idle(&self) -> ErrorResult {
        if self.removed.get() || self.updating.get() || self.owner.is_closed() {
            return Err(Error::InvalidState(None));
        }
        Ok(())
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    fn Mode(&self) -> AppendMode {
        match self.backend.mode() {
            SourceBufferMode::Segments => AppendMode::Segments,
            SourceBufferMode::Sequence => AppendMode::Sequence,
        }
    }

    fn SetMode(&self, mode: AppendMode) -> ErrorResult {
        self.require_idle()?;
        let mode = match mode {
            AppendMode::Segments => SourceBufferMode::Segments,
            AppendMode::Sequence => SourceBufferMode::Sequence,
        };
        self.backend.set_mode(mode).map_err(dom_error)?;
        self.owner.open();
        Ok(())
    }

    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.backend.timestamp_offset())
    }

    fn SetTimestampOffset(&self, value: Finite<f64>) -> ErrorResult {
        self.require_idle()?;
        self.backend
            .set_timestamp_offset(*value)
            .map_err(dom_error)?;
        self.owner.open();
        Ok(())
    }

    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.backend.append_window_start())
    }

    fn SetAppendWindowStart(&self, value: Finite<f64>) -> ErrorResult {
        self.require_idle()?;
        if *value < 0.0 || *value >= self.backend.append_window_end() {
            return Err(Error::Type(c"Invalid append window start".into()));
        }
        self.backend
            .set_append_window_start(*value)
            .map_err(dom_error)
    }

    fn AppendWindowEnd(&self) -> f64 {
        self.backend.append_window_end()
    }

    fn SetAppendWindowEnd(&self, value: f64) -> ErrorResult {
        self.require_idle()?;
        if value.is_nan() || value <= self.backend.append_window_start() {
            return Err(Error::Type(c"Invalid append window end".into()));
        }
        self.backend.set_append_window_end(value).map_err(dom_error)
    }

    fn Updating(&self) -> bool {
        self.updating()
    }

    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        if self.removed.get() {
            return Err(Error::InvalidState(None));
        }
        let mut ranges = TimeRangesContainer::default();
        for range in self.backend.buffered().map_err(dom_error)? {
            let _ = ranges.add(range.start, range.end);
        }
        Ok(TimeRanges::new(cx, self.global().as_window(), ranges))
    }

    fn AppendBuffer(&self, buffer: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        self.update(|callback| {
            self.backend
                .append(get_buffer_source_copy((&buffer).into()), callback)
        })
    }

    fn Abort(&self) -> ErrorResult {
        if self.removed.get() || self.owner.is_closed() {
            return Err(Error::InvalidState(None));
        }
        self.backend.abort().map_err(dom_error)
    }

    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        let start = *start;
        if start < 0.0 || end <= start || end.is_nan() {
            return Err(Error::Type(c"Invalid removal range".into()));
        }
        self.update(|callback| self.backend.remove(start, end, callback))
    }

    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);
    event_handler!(update, GetOnupdate, SetOnupdate);
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);
    event_handler!(error, GetOnerror, SetOnerror);
    event_handler!(abort, GetOnabort, SetOnabort);
}
