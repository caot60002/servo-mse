/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::ServoMedia;
use servo_media::player::{MediaSourceBackend, MediaSourceEndError, MediaSourceError};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, ReadyState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::sourcebufferlist::SourceBufferList;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    #[no_trace]
    #[ignore_malloc_size_of = "Native media backend"]
    backend: Arc<dyn MediaSourceBackend>,
    state: Cell<ReadyState>,
    source_buffers: Dom<SourceBufferList>,
    active_buffers: Dom<SourceBufferList>,
}

impl MediaSource {
    pub(crate) fn backend(&self) -> &dyn MediaSourceBackend {
        self.backend.as_ref()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state.get() == ReadyState::Closed
    }

    pub(crate) fn open(&self) {
        if self.state.replace(ReadyState::Open) != ReadyState::Open {
            self.queue_event(Atom::from("sourceopen"));
        }
    }

    pub(crate) fn close(&self) {
        if self.state.replace(ReadyState::Closed) != ReadyState::Closed {
            self.backend.detach();
            self.active_buffers.clear();
            self.source_buffers.clear();
            self.queue_event(Atom::from("sourceclose"));
        }
    }

    pub(crate) fn buffer_updated(&self, buffer: &SourceBuffer) {
        if self.backend.is_active_buffer(buffer.backend()) && !self.active_buffers.contains(buffer)
        {
            self.active_buffers.add(buffer);
        }
    }

    fn queue_event(&self, event: Atom) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(
                media_source_event: move |cx| {
                    this.root().upcast::<EventTarget>().fire_event(cx, event);
                }
            ));
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<Self>> {
        let backend = ServoMedia::get()
            .create_media_source()
            .ok_or(Error::NotSupported(None))?;
        let buffers = SourceBufferList::new(cx, window);
        let active = SourceBufferList::new(cx, window);
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                backend,
                state: Cell::new(ReadyState::Closed),
                source_buffers: Dom::from_ref(&buffers),
                active_buffers: Dom::from_ref(&active),
            }),
            window,
            proto,
        ))
    }

    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.source_buffers)
    }

    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.active_buffers)
    }

    fn ReadyState(&self) -> ReadyState {
        self.state.get()
    }

    fn Duration(&self) -> f64 {
        self.backend
            .duration()
            .filter(|_| !self.is_closed())
            .unwrap_or(f64::NAN)
    }

    fn SetDuration(&self, value: f64) -> ErrorResult {
        if value.is_nan() || value < 0.0 {
            return Err(Error::Type(c"The duration must be nonnegative".into()));
        }
        if self.state.get() != ReadyState::Open || self.source_buffers.any_updating() {
            return Err(Error::InvalidState(None));
        }
        self.backend.set_duration(value).map_err(dom_error)
    }

    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        media_type: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        if media_type.is_empty() {
            return Err(Error::Type(c"The media type is empty".into()));
        }
        if self.state.get() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }
        let backend = self
            .backend
            .add_buffer(&media_type.str())
            .map_err(dom_error)?;
        let buffer = SourceBuffer::new(cx, self, backend);
        self.source_buffers.add(&buffer);
        Ok(buffer)
    }

    fn RemoveSourceBuffer(&self, buffer: &SourceBuffer) -> ErrorResult {
        if !self.source_buffers.contains(buffer) {
            return Err(Error::NotFound(None));
        }
        self.backend
            .remove_buffer(buffer.backend())
            .map_err(dom_error)?;
        buffer.mark_removed();
        self.active_buffers.remove(buffer);
        self.source_buffers.remove(buffer);
        Ok(())
    }

    fn EndOfStream(&self, error: Option<EndOfStreamError>) -> ErrorResult {
        if self.state.get() != ReadyState::Open || self.source_buffers.any_updating() {
            return Err(Error::InvalidState(None));
        }
        let error = error.map(|error| match error {
            EndOfStreamError::Network => MediaSourceEndError::Network,
            EndOfStreamError::Decode => MediaSourceEndError::Decode,
        });
        self.backend.end(error).map_err(dom_error)?;
        self.state.set(ReadyState::Ended);
        self.queue_event(Atom::from("sourceended"));
        Ok(())
    }

    fn IsTypeSupported(_global: &Window, media_type: DOMString) -> bool {
        ServoMedia::get().supports_media_source_type(&media_type.str())
    }

    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}

pub(crate) fn dom_error(error: MediaSourceError) -> Error {
    match error {
        MediaSourceError::InvalidState => Error::InvalidState(None),
        MediaSourceError::Type => Error::Type(c"Invalid Media Source parameter".into()),
        MediaSourceError::NotSupported => Error::NotSupported(None),
        MediaSourceError::NotFound => Error::NotFound(None),
        MediaSourceError::QuotaExceeded => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
    }
}
