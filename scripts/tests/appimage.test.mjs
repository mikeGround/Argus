import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import test from "node:test";
import { RUNTIME, checkRuntime, contents, desktopEntry } from "../appimage.mjs";

const root = resolve(import.meta.dirname, "../..");

test("another runtime than the pinned one is refused", () => {
  assert.throws(() => checkRuntime(Buffer.from("runtime")), /unexpected AppImage runtime/);
  assert.match(RUNTIME.url, /\/download\/\d{8}\//);
});

test("the menu entry starts argus by name and carries the version", () => {
  const entry = desktopEntry(readFileSync(join(root, "packaging/linux/argus.desktop.in"), "utf8"), "1.2.3");
  assert.match(entry, /^Exec=argus$/m);
  assert.match(entry, /^X-AppImage-Version=1\.2\.3$/m);
  assert.throws(() => desktopEntry("[Desktop Entry]\n", "1.2.3"), /@EXEC@/);
});

test("the helper sits next to the program and the licenses are included", () => {
  const paths = Object.keys(contents("/build"));
  for (const path of ["usr/bin/argus", "usr/bin/argus-helperd", "usr/share/doc/argus/LICENSE", "usr/share/doc/argus/THIRD-PARTY-NOTICES.txt"]) assert.ok(paths.includes(path));
});
