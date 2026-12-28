use super::{CompositorGpuHint, WgpuContext, WgpuSurfaceConfig, create_surface};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};

pub(super) fn open<W>(
    window: &W,
    handle: RawWindowHandle,
    config: &WgpuSurfaceConfig,
    compositor_gpu: Option<CompositorGpuHint>,
    recovering: bool,
) -> anyhow::Result<(WgpuContext, wgpu::Surface<'static>)>
where
    W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
{
    let attempt = |backends, reject_software| -> anyhow::Result<_> {
        let instance =
            WgpuContext::instance_with_backends(Some(Box::new(window.clone())), backends);
        let surface = create_surface(&instance, handle)?;
        let context = WgpuContext::new_with_options(
            instance,
            &surface,
            config,
            compositor_gpu,
            reject_software,
        )?;
        Ok((context, surface))
    };

    // An explicit GPU selection needs the full list, including GL adapters.
    #[cfg(target_os = "linux")]
    if std::env::var_os("GPUI_DEVICE_ID").is_none() {
        match attempt(wgpu::Backends::VULKAN, true) {
            Ok((context, surface)) => {
                let info = context.adapter.get_info();
                if prefer_vulkan(info.device_type, info.vendor, info.device, compositor_gpu) {
                    return Ok((context, surface));
                }
                log::info!("Retrying with the full GPU adapter ranking");
            }
            Err(error) => log::info!("Vulkan hardware initialization failed: {error}"),
        }
    }

    // Retry with the original adapter ranking and a fresh surface. Recovery
    // must keep rejecting software while the physical device comes back.
    attempt(wgpu::Backends::VULKAN | wgpu::Backends::GL, recovering)
}

#[cfg(target_os = "linux")]
fn prefer_vulkan(
    kind: wgpu::DeviceType,
    vendor: u32,
    device: u32,
    compositor: Option<CompositorGpuHint>,
) -> bool {
    // The GLES backend can report an integrated GPU. Preserve its priority
    // above virtual and unknown Vulkan devices when all backends are ranked.
    matches!(
        kind,
        wgpu::DeviceType::DiscreteGpu | wgpu::DeviceType::IntegratedGpu
    ) && compositor.is_none_or(|hint| {
        hint.device_id == 0 || (vendor == hint.vendor_id && device == hint.device_id)
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{CompositorGpuHint, prefer_vulkan};
    use wgpu::DeviceType::*;

    #[test]
    fn fast_path_keeps_hardware_and_compositor_preferences() {
        let hint = Some(CompositorGpuHint {
            vendor_id: 1,
            device_id: 2,
        });
        assert!(prefer_vulkan(IntegratedGpu, 1, 2, hint));
        assert!(prefer_vulkan(DiscreteGpu, 7, 8, None));
        assert!(!prefer_vulkan(DiscreteGpu, 7, 8, hint));
        for kind in [Cpu, VirtualGpu, Other] {
            assert!(!prefer_vulkan(kind, 1, 2, None));
        }
    }
}
