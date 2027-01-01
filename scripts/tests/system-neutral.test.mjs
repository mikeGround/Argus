import assert from "node:assert/strict";
import test from "node:test";
import { systemNeutralErrors } from "../lib/system-neutral.mjs";

const check = (texts, linux = {}) => systemNeutralErrors(new Map(Object.entries(texts)), new Map(Object.entries(linux)), ["tasks.explorer."]);

test("a text both systems show cannot name Windows", () => {
  assert.deepEqual(check({ "a.b": "The system denied it." }), []);
  assert.match(check({ "a.b": "Windows denied it." })[0], /^a\.b: names Windows/);
  assert.match(check({ "a.b": { one: "one window", other: "{count} Windows services" } })[0], /^a\.b: names Windows/);
});
test("Windows-only features and texts with a Linux version may name it", () => {
  assert.deepEqual(check({ "tasks.explorer.title": "Restart Windows Explorer" }), []);
  assert.deepEqual(check({ "a.b": "Starts with Windows" }, { "a.b": "Starts with the system, as root" }), []);
});
test("a Linux text that repeats the common one is reported", () => {
  assert.match(check({ "a.b": "Access denied." }, { "a.b": "Access denied." })[0], /^a\.b: the Linux text is the same/);
  assert.deepEqual(check({ "a.b": { one: "1", other: "{count}" } }, { "a.b": { one: "1", other: "{count} in all" } }), []);
});
