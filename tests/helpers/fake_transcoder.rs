//! Port of `test/helpers/fake-transcoder.ts`: the T7 fake transcoder. Records the host of every session, the scheduler
//! commands it receives, and its closes.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use neolab_media_engine::media::scheduler::SchedulerCommand;
use neolab_media_engine::transcode::types::{Transcoder, TranscoderFactory, TranscoderHost};

#[derive(Default)]
pub struct FakeTranscoder {
    pub hosts: Rc<RefCell<Vec<Rc<TranscoderHost>>>>,
    pub commands: Rc<RefCell<Vec<SchedulerCommand>>>,
    pub closes: Rc<Cell<u32>>,
}

struct Fake {
    closes: Rc<Cell<u32>>,
    unsubscribe: Box<dyn Fn()>,
}

impl Transcoder for Fake {
    fn close(&self) {
        self.closes.set(self.closes.get() + 1);
        (self.unsubscribe)();
    }
}

impl FakeTranscoder {
    pub fn new() -> FakeTranscoder {
        FakeTranscoder::default()
    }

    /// `factory`: records the host, subscribes to the scheduler commands.
    pub fn factory(&self) -> TranscoderFactory {
        let (hosts, commands, closes) = (
            Rc::clone(&self.hosts),
            Rc::clone(&self.commands),
            Rc::clone(&self.closes),
        );
        Rc::new(move |host: TranscoderHost| {
            let commands = Rc::clone(&commands);
            let unsubscribe = host
                .scheduler
                .subscribe(Rc::new(move |c| commands.borrow_mut().push(c.clone())));
            hosts.borrow_mut().push(Rc::new(host));
            Rc::new(Fake {
                closes: Rc::clone(&closes),
                unsubscribe,
            }) as Rc<dyn Transcoder>
        })
    }
}
