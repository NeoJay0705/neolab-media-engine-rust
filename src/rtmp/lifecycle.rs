//! Port of `node:src/rtmp/lifecycle.ts`.

use super::sink::CloseReason;

/// `Snapshot.state`: admitting: hook pending; publishing: admitted, not ready; ready: sink reported ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotState {
    Admitting,
    Publishing,
    Ready,
}

impl SnapshotState {
    pub fn as_str(self) -> &'static str {
        match self {
            SnapshotState::Admitting => "admitting",
            SnapshotState::Publishing => "publishing",
            SnapshotState::Ready => "ready",
        }
    }
}

/// Public view of a registered connection (design §3.1). All times are epoch ms.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub connection_id: String,
    pub stream_id: Option<String>,
    pub state: SnapshotState,
    pub stalled: bool,
    /// When the connectionId was assigned.
    pub started_at: i64,
    /// `Date.now()` at the last audio/video message; `None` before the first one.
    pub last_media_at: Option<i64>,
}

/// Lifecycle notifications of the RTMP layer (design §3.4). Callbacks must not panic (Node: throw); if they do, the
/// error is logged. All methods take `&self`: an observer keeps its state in `Cell`/`RefCell`.
pub trait LifecycleObserver {
    /// At most once per connection, never after close.
    fn ready(&self, s: &Snapshot);
    fn stalled(&self, s: &Snapshot);
    fn recovered(&self, s: &Snapshot);
    /// Exactly once for every connection that received a connectionId; never for others.
    fn closed(&self, s: &Snapshot, reason: CloseReason);
}

/// `NOOP_OBSERVER`.
pub struct NoopObserver;

impl LifecycleObserver for NoopObserver {
    fn ready(&self, _s: &Snapshot) {}
    fn stalled(&self, _s: &Snapshot) {}
    fn recovered(&self, _s: &Snapshot) {}
    fn closed(&self, _s: &Snapshot, _reason: CloseReason) {}
}
