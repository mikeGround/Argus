//! Non-Windows stand-in for `startup_timeline`. The cold-start timeline is
//! measured for the Windows task manager entry (its handshake and the GPUI
//! Windows activity hooks); other platforms record nothing.

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub(crate) enum Step {
    LogReady,
    PresentationProbe,
    DeviceReady,
    WindowCreated,
    CollectorBuilt,
    NetworkReady,
    FirstSnapshotSent,
    FirstSnapshotAccepted,
    ReadySet,
    CommitReceived,
    Shown,
    Done,
}

pub(crate) fn mark(_step: Step) {}

#[allow(dead_code)]
pub(crate) fn finish(_incomplete: bool) {}
