//! Non-Windows stand-in for the task manager launcher handshake. Argus
//! replaces the Windows Task Manager only on Windows, so no launcher ever
//! waits for this window here.
use super::{Context, Desktop, Window};

pub(in crate::frontend) const TASK_MANAGER_FADE: &str = "motion.taskManager";

#[derive(Default)]
pub(in crate::frontend) struct TaskManagerActivation {
    pub(super) pending: bool,
}

impl Desktop {
    pub(super) fn task_manager_requested(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.task_manager.pending = false;
    }
}
