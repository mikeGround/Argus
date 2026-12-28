// Package the Linux release build as an x86-64 AppImage.
//
//   node scripts/build.mjs
//   node scripts/appimage.mjs --runtime <runtime-x86_64> [--from <folder>] [--out <folder>]
//
// The runtime is the program that mounts the image; it is not downloaded here.
// Take runtime-x86_64 from the address --runtime-url prints. Needs mksquashfs
// (squashfs-tools).
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { parseArgs } from "node:util";

const root = resolve(import.meta.dirname, "..");
const ID = "dev.argus.taskmanager";
export const RUNTIME = {
  url: "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64",
  sha256: "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d",
};

const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");

/** Where every file of the image comes from, by its path in it. */
export function contents(from) {
  return {
    "usr/bin/argus": [join(from, "argus"), 0o755],
    "usr/bin/argus-helperd": [join(from, "argus-helperd"), 0o755],
    [`usr/share/icons/hicolor/scalable/apps/${ID}.svg`]: [join(root, "resources/logo.svg"), 0o644],
    "usr/share/doc/argus/LICENSE": [join(root, "LICENSE"), 0o644],
    "usr/share/doc/argus/THIRD-PARTY-NOTICES.txt": [join(root, "THIRD-PARTY-NOTICES.txt"), 0o644],
  };
}

export function desktopEntry(template, version) {
  const entry = template.replace("@EXEC@", "argus");
  if (entry === template) throw new Error("argus.desktop.in has no @EXEC@");
  return `${entry.trimEnd()}\nX-AppImage-Version=${version}\n`;
}

export function checkRuntime(bytes) {
  const found = digest(bytes);
  if (found !== RUNTIME.sha256) throw new Error(`unexpected AppImage runtime ${found}; take ${RUNTIME.url}`);
}

function main() {
  const { values } = parseArgs({ options: { runtime: { type: "string" }, from: { type: "string" }, out: { type: "string" }, "runtime-url": { type: "boolean" } } });
  if (values["runtime-url"]) return console.log(RUNTIME.url);
  if (!values.runtime) throw new Error(`--runtime is missing: download ${RUNTIME.url}`);
  const runtime = readFileSync(values.runtime);
  checkRuntime(runtime);
  const from = resolve(values.from ?? join(root, "target/release"));
  const out = resolve(values.out ?? join(root, "target/appimage"));
  const { version } = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  mkdirSync(out, { recursive: true });
  const stage = mkdtempSync(join(out, ".stage-"));
  try {
    const app = join(stage, "AppDir");
    for (const [path, [source, mode]] of Object.entries(contents(from))) {
      const target = join(app, path);
      mkdirSync(dirname(target), { recursive: true });
      copyFileSync(source, target);
      chmodSync(target, mode);
    }
    const entry = `usr/share/applications/${ID}.desktop`;
    mkdirSync(dirname(join(app, entry)), { recursive: true });
    const template = readFileSync(join(root, "packaging/linux/argus.desktop.in"), "utf8");
    writeFileSync(join(app, entry), desktopEntry(template, version), { mode: 0o644 });
    const icon = `usr/share/icons/hicolor/scalable/apps/${ID}.svg`;
    // What the runtime starts and what desktops look for, at the top.
    symlinkSync("usr/bin/argus", join(app, "AppRun"));
    symlinkSync(entry, join(app, `${ID}.desktop`));
    symlinkSync(icon, join(app, `${ID}.svg`));
    symlinkSync(icon, join(app, ".DirIcon"));
    const squash = join(stage, "image.squashfs");
    // Without times and owners, the same programs give the same image.
    const packed = spawnSync("mksquashfs", [app, squash, "-noappend", "-comp", "zstd", "-all-root", "-mkfs-time", "0", "-all-time", "0", "-no-progress", "-quiet"], { stdio: "inherit" });
    if (packed.error) throw packed.error;
    if (packed.status !== 0) throw new Error(`mksquashfs exited ${packed.status}`);
    const image = Buffer.concat([runtime, readFileSync(squash)]);
    const name = `Argus_${version}_x86_64.AppImage`;
    writeFileSync(join(out, name), image);
    chmodSync(join(out, name), 0o755);
    writeFileSync(join(out, `${name}.sha256`), `${digest(image)}  ${name}\n`);
    console.log(`${join(out, name)}: ${(image.length / 1e6).toFixed(1)} MB`);
  } finally {
    // The folder this run made above, under the output folder.
    rmSync(stage, { recursive: true, force: true });
  }
}

if (process.argv[1] === import.meta.filename) main();
