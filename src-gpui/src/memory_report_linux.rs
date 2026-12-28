//! Non-Windows stand-in for the memory report. The report reads the
//! process's Windows working set and GPU memory with owner-published
//! gauges; elsewhere the allocator still counts and nothing is reported.
#[path = "memory_report/allocator.rs"]
pub(crate) mod allocator;

use argus_core::diagnostics::memory::Estimate;
use argus_view_logic::page::Page;

type UiSizes = [(&'static str, Option<Estimate>); 10];

pub(crate) fn publish_ui(_sizes: UiSizes) {}

pub(crate) fn page(_page: Page) {}

pub(crate) fn monitors(_desktop: bool, _open: bool, _taskbar: bool) {}

pub(crate) fn window(_state: crate::sampler::WindowState) {}

pub(crate) fn finish() {}
