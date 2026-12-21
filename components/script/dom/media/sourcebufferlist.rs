/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::SourceBufferListBinding::SourceBufferListMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::eventtarget::EventTarget;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct SourceBufferList {
    eventtarget: EventTarget,
    buffers: DomRefCell<Vec<Dom<SourceBuffer>>>,
}

impl SourceBufferList {
    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                buffers: DomRefCell::new(Vec::new()),
            }),
            window,
        )
    }

    pub(crate) fn add(&self, buffer: &SourceBuffer) {
        self.buffers.borrow_mut().push(Dom::from_ref(buffer));
        self.queue_event(Atom::from("addsourcebuffer"));
    }

    pub(crate) fn contains(&self, buffer: &SourceBuffer) -> bool {
        self.buffers
            .borrow()
            .iter()
            .any(|entry| std::ptr::eq(&**entry, buffer))
    }

    pub(crate) fn remove(&self, buffer: &SourceBuffer) {
        let index = self
            .buffers
            .borrow()
            .iter()
            .position(|entry| std::ptr::eq(&**entry, buffer));
        if let Some(index) = index {
            self.buffers.borrow_mut().remove(index);
            self.queue_event(Atom::from("removesourcebuffer"));
        }
    }

    pub(crate) fn clear(&self) {
        if !self.buffers.borrow().is_empty() {
            for buffer in self.buffers.borrow_mut().drain(..) {
                buffer.mark_removed();
            }
            self.queue_event(Atom::from("removesourcebuffer"));
        }
    }

    pub(crate) fn any_updating(&self) -> bool {
        self.buffers.borrow().iter().any(|buffer| buffer.updating())
    }

    fn queue_event(&self, event: Atom) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(
                source_buffer_list_event: move |cx| {
                    this.root().upcast::<EventTarget>().fire_event(cx, event);
                }
            ));
    }
}

impl SourceBufferListMethods<crate::DomTypeHolder> for SourceBufferList {
    fn Length(&self) -> u32 {
        self.buffers.borrow().len() as u32
    }

    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<SourceBuffer>> {
        self.buffers
            .borrow()
            .get(index as usize)
            .map(|buffer| DomRoot::from_ref(&**buffer))
    }

    event_handler!(addsourcebuffer, GetOnaddsourcebuffer, SetOnaddsourcebuffer);
    event_handler!(
        removesourcebuffer,
        GetOnremovesourcebuffer,
        SetOnremovesourcebuffer
    );
}
