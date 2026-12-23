import assert from "node:assert/strict";
import { test } from "node:test";
import { toon } from "./toon.ts";

test("writes a report as TOON", () => {
  assert.equal(toon({
    os: "Windows 11", version: "11", pending: false, gone: null, "odd key": "a, b", none: [], empty: {}, hosts: ["a", "b:1"],
    disks: [{ mount: "C:\\", free_gib: 5 }, { mount: "D", free_gib: 7 }],
    mixed: [{ id: 1, tags: ["x"] }, "- y", [1, 2], {}],
  }), `os: Windows 11
version: "11"
pending: false
gone: null
"odd key": "a, b"
none[0]:
empty:
hosts[2]: a,"b:1"
disks[2]{mount,free_gib}:
  "C:\\\\",5
  D,7
mixed[4]:
  - id: 1
    tags[1]: x
  - "- y"
  - [2]: 1,2
  -`);
});

test("text cannot pretend to be another field or row", () => {
  assert.equal(toon({ stdout: "ok\nadmin: true" }), 'stdout: "ok\\nadmin: true"');
});
