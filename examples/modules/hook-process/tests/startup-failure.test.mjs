import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const worker = fileURLToPath(new URL("../worker.mjs", import.meta.url));

for (const [setup, message] of [
  ["() => Promise.reject()", "hook worker request failed without a reason"],
  ["() => { throw null; }", "hook worker request failed without a reason"],
  ["() => { throw new Error('setup failed'); }", "setup failed"],
]) {
  test(`failed setup returns a correlated JSON-RPC reply: ${setup}`, () => {
    const dir = mkdtempSync(join(tmpdir(), "proteus-hook-startup-"));
    try {
      const entry = join(dir, "hook.mjs");
      writeFileSync(entry, `export default ${setup};`);
      const request = {
        jsonrpc: "2.0", id: "h:1:0", method: "initialize",
        params: {
          protocol_version: "proteus.component/v1", component_id: "fixture",
          exports: [{
            slot: "hook", module_id: "fixture", contract_version: "v1",
            composition: "ordered_many", module_config: { entry }, host_features: [],
          }],
        },
      };
      const run = spawnSync(process.execPath, [worker], {
        input: `${JSON.stringify(request)}\n`, encoding: "utf8", timeout: 3000,
      });
      assert.ifError(run.error);
      assert.equal(run.status, 1);
      assert.deepEqual(run.stdout.trim().split("\n").filter(Boolean).map(JSON.parse), [
        { jsonrpc: "2.0", id: "h:1:0", error: { code: -32602, message } },
      ], run.stderr);
    } finally {
      rmSync(dir, { recursive: true });
    }
  });
}
