//! The Linux stand-in for `privilege_router.rs`.

use argus_app::ports::{PrivilegeRouter, PrivilegedOperation, PrivilegedRoute};
use argus_core::actions::ActionError;
use argus_core::handles::HandleReport;

pub(crate) struct ServicePrivilegeRouter;

/// The helper is asked where the operation is carried out (`actions::linux`),
/// so nothing is routed here, and there is no kernel driver to ready.
impl PrivilegeRouter for ServicePrivilegeRouter {
    fn is_own_service(&self, name: &str) -> bool {
        crate::service::is_own_service(name)
    }

    fn validate_operation(&self, _op: &PrivilegedOperation) -> Result<(), ActionError> {
        Ok(())
    }

    fn route(&self, _op: &PrivilegedOperation) -> Result<PrivilegedRoute, String> {
        Ok(PrivilegedRoute::Absent)
    }

    fn ensure_kernel_sensors_ready(
        &self,
        _replace: bool,
    ) -> Result<(), argus_app::ports::KernelSensorError> {
        Err(argus_app::ports::KernelSensorError {
            message: crate::errors::format_driver_error(&crate::service::DriverError::Unsupported),
            reboot_required: false,
            replaceable: false,
            help: None,
        })
    }

    fn kernel_sensors_diagnostic_status(&self) -> String {
        crate::service::driver::diagnostic_status()
    }

    fn find_handle_lockers(&self, _paths: Vec<String>) -> HandleReport {
        HandleReport::default()
    }
}
