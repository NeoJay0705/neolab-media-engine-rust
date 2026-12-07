//! R1.2: the state of a transcoder session is freed when the session ends. The run owns its session (`Run.session`), the
//! session owns the handlers, and the handlers used to own the run: an `Rc` cycle that kept every finished run (its session,
//! the session's handlers and, for the real session, its `Inner`) alive for ever, one per restart. The fake session of the rig
//! holds the handlers exactly like the real one, so a `Weak` to a finished session shows whether the run (the only other owner
//! of the session besides the rig) is gone.

mod helpers;

use std::rc::{Rc, Weak};

use helpers::transcoder_rig::{FakeSession, TcRig, TcRigOptions};
use neolab_media_engine::transcode::transcoder::SessionLike;

/// Drops the rig's own references to the sessions in `keep..` positions' complement: only the last `keep` stay.
fn release_all_but_last(t: &TcRig) -> Vec<Weak<FakeSession>> {
    let mut v = t.sessions.borrow_mut();
    let n = v.len();
    let gone: Vec<Weak<FakeSession>> = v[..n - 1].iter().map(Rc::downgrade).collect();
    v.drain(..n - 1);
    gone
}

/// Sessions that failed (and restarted) or ended are freed; the running one is not; closing the transcoder frees it too.
#[test]
fn a_finished_session_and_its_run_state_are_freed() {
    let t = TcRig::new(TcRigOptions {
        restart_max_delay_ms: Some(1000),
        ..Default::default()
    });
    t.feed_to(2500);
    assert_eq!(t.session_count(), 1);
    t.last().fail_exit(); // failure -> restart
    t.feed_to(8000);
    assert_eq!(t.session_count(), 2);
    t.last().fail_exit();
    t.feed_to(14000);
    assert_eq!(t.session_count(), 3);
    t.last().end(); // the session ends by itself (`done`)
    t.feed_to(20000);
    assert_eq!(t.session_count(), 4);

    // the first three sessions are over; only the rig still refers to them
    let gone = release_all_but_last(&t);
    assert_eq!(gone.len(), 3);
    for (i, w) in gone.iter().enumerate() {
        assert!(
            w.upgrade().is_none(),
            "session {i} (and its run) is still alive"
        );
    }

    // the running session is alive until the transcoder is closed
    let last = Rc::downgrade(&t.last());
    assert!(last.upgrade().is_some());
    t.tc.close();
    t.sessions.borrow_mut().clear();
    assert!(
        last.upgrade().is_none(),
        "the closed session is still alive"
    );
}
