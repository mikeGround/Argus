# Argus patches to gpui_platform_linux 0.3.0

A Wayland window can leave the screen and come back (`src/linux/wayland/argus_unmap.rs`): upstream has no call for it, and Argus hides its main window in the tray. `PlatformWindow::unmap_window` gives up the swapchain, then the surface's buffer. `map_window` tells the compositor the title, application name, limits and state again, as an unmapped `xdg_toplevel` has lost them, and waits for a new first configure before drawing. A window opened with `show: false` waits for `map_window` in the same way; upstream shows it at once. Configures that arrive while the window is unmapped are ignored.

`PlatformWindow::activate_with_token` raises a window with an `xdg_activation_v1` token that the desktop gave out for a click on the tray icon, a global shortcut or a second start. Upstream takes a token only from the environment at startup.

In a Wayland session, windows of the kind `PopUp` open on an X11 connection beside the Wayland one, through XWayland (`src/linux/argus_overlay.rs`), as no Wayland window may choose its place. The connection runs on the platform's own loop, is made for the first pop-up and closed after the last. Without XWayland pop-ups stay Wayland windows.

Source: crates.io `gpui_platform_linux` 0.3.0. The upstream Apache-2.0 license and package metadata are retained.
