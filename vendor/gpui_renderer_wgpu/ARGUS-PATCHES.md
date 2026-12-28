# Argus patches to gpui_renderer_wgpu 0.3.0

Linux tries a hardware Vulkan device against the window surface before initializing OpenGL. If it cannot configure the surface, or a known compositor GPU differs, it retries with the upstream Vulkan and GL adapter selection. Explicit device selection goes directly through the upstream ranking. Additional windows reuse the established context. Recovery follows the same sequence and continues to reject software devices.
