//! The taskbar monitor, which lies in the Windows taskbar: the interface asks
//! the same questions on Linux, and there is never one to answer for.

use crate::settings::{Gap, TaskbarMonitor, TaskbarPlace, ValueFormat};
use crate::tray_anchor::Anchor;
pub(crate) use argus_view_logic::taskbar_layout::Target as TaskbarTarget;
pub(crate) use argus_view_logic::taskbar_layout::{Group as TaskbarGroup, Look as TaskbarLook};

/// Where the monitor lies, as the settings page offers its offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    pub side: TaskbarPlace,
    pub vertical: bool,
    pub offset: u16,
    pub whole: Option<u16>,
    pub most: u16,
}

/// What the interface asks of the monitor being moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskbarAdjust {
    Start,
    To(u16),
    By(i32),
    TestDrag(i32),
    End { keep: bool },
}

/// The monitor being moved, as the interface shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TaskbarAdjusted {
    pub reach: Reach,
    pub cut: usize,
    pub moved: bool,
    pub held: bool,
    pub taskbar: isize,
}

pub fn taskbar_place(monitor: &TaskbarMonitor) -> TaskbarPlace {
    monitor.place.unwrap_or(TaskbarPlace::Tray)
}

pub fn taskbar_reach() -> Option<Reach> {
    None
}

pub fn taskbar_adjust(_ask: TaskbarAdjust) {}

pub fn taskbar_adjusted() -> Option<TaskbarAdjusted> {
    None
}

pub fn taskbar_light() -> bool {
    false
}

pub fn taskbar_cut() -> Vec<String> {
    Vec::new()
}

pub fn taskbar_color(light: bool) -> u32 {
    if light { 0x00f3_f3f3 } else { 0x0020_2020 }
}

pub fn taskbar_default_family() -> String {
    String::new()
}

/// The taskbar monitor drawn for a preview.
pub struct TaskbarPreview {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub values: Vec<(String, [i32; 4])>,
    pub seams: Vec<[i32; 4]>,
}

pub fn taskbar_gaps(
    _groups: &[TaskbarGroup],
    _look: TaskbarLook,
    _family: &str,
    _scale: f32,
    _gap: Gap,
) -> Vec<[i32; 4]> {
    Vec::new()
}

pub fn taskbar_preview(
    _groups: &[TaskbarGroup],
    _look: TaskbarLook,
    _family: &str,
    _light: bool,
    _scale: f32,
) -> Option<TaskbarPreview> {
    None
}

pub fn taskbar_monitor_rect() -> Option<[i32; 4]> {
    None
}

pub fn taskbar_monitor_on() -> Option<(String, bool)> {
    None
}

pub fn taskbar_monitor_anchor() -> Option<Anchor> {
    None
}

pub fn taskbar_hovered() -> Option<(TaskbarTarget, Anchor)> {
    None
}

pub fn taskbar_lit() -> Option<(TaskbarTarget, [i32; 4], Vec<[i32; 4]>)> {
    None
}

pub fn set_taskbar_readings(_groups: Vec<TaskbarGroup>, _format: ValueFormat) {}

pub fn clear_preview_painter() {}

pub fn set_test_taskbar_edge(_edge: &str) -> bool {
    false
}

pub fn set_test_taskbar_length(_length: Option<i32>) {}

pub fn set_test_taskbar_hover(_target: Option<TaskbarTarget>) {}

pub fn set_test_taskbar_work(_height: Option<i32>) {}

pub fn rest_on_test_taskbar(_target: TaskbarTarget) -> Option<(TaskbarTarget, Anchor)> {
    None
}

pub fn test_taskbar_panel_anchor() -> Option<Anchor> {
    None
}
