// One text serves the Windows and the Linux build unless the facts differ
// (`docs/development/i18n.md#linux-版的用语`).

/**
 * Keys, or the groups they begin with, whose texts name Windows: they are
 * about a feature, a component or a message that the Linux build never shows.
 */
export const WINDOWS_ONLY = [
  // The installer, the portable build and updates.
  "installer.",
  "native.installer.",
  "shell.portable.",
  "onboarding.update.",
  "settings.update.",
  "settings.portableCleanup.",
  // The privileged service of Windows, elevation and the task manager's place.
  "native.service.",
  "native.admin.",
  "native.taskManager.",
  "onboarding.taskManager.",
  "onboarding.privilege.features.control",
  "settings.administrator.",
  "settings.privilege.install.portableWarning",
  "settings.privilege.uninstall.",
  "settings.privilege.deletePending",
  "settings.taskManager.",
  "tasks.danger.",
  "tasks.error.identityUnavailable",
  "tasks.otherUser.",
  // Sensors and readings that come from Windows interfaces.
  "native.sensorSetup.",
  "settings.sensors.",
  "performance.cpu.columnOsC",
  "performance.cpu.idle",
  "performance.disk.errorCode",
  "performance.disk.held.",
  "performance.disk.sources.windows",
  "performance.disk.vendorDriver",
  "performance.gpu.sources.rapl",
  "performance.gpu.sources.wddm",
  "processes.columns.networkSlotsFull",
  // What `platform.rs` leaves out of the Linux build.
  "actions.debug.",
  "actions.dump.",
  "components.taskbar.",
  "details.signature.",
  "processes.column.memoryPriority.",
  "processes.cores.sets.",
  "services.control.openConsoleTitle",
  "services.delete.",
  "services.packaged.",
  "settings.motion.window.",
  "tasks.explorer.",
];

const spoken = (value) => (typeof value === "string" ? [value] : Object.values(value));

/**
 * What keeps one language's texts from serving both systems. `texts` maps the
 * full keys of its catalog to text or plural forms, `linux` those of its
 * `resources/linux-texts` file.
 */
export function systemNeutralErrors(texts, linux, windowsOnly = WINDOWS_ONLY) {
  const errors = [];
  for (const [key, value] of texts) {
    if (linux.has(key) || windowsOnly.some((prefix) => key.startsWith(prefix))) continue;
    if (spoken(value).some((text) => text.includes("Windows"))) errors.push(`${key}: names Windows, but the Linux build shows it too; say "the system", or list the key in scripts/lib/system-neutral.mjs`);
  }
  for (const [key, value] of linux) {
    if (JSON.stringify(value) === JSON.stringify(texts.get(key))) errors.push(`${key}: the Linux text is the same as the common one; remove it from resources/linux-texts`);
  }
  return errors;
}
