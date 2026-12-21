import assert from "node:assert/strict";
import childProcess from "node:child_process";
import { once } from "node:events";
import { syncBuiltinESMExports } from "node:module";
import { test } from "node:test";
import { runCommand } from "../command.mjs";

test("an unencodable or canceled local payload does not start a command", async () => {
  const spawn = childProcess.spawn;
  const closed = [];
  childProcess.spawn = (...args) => {
    const child = spawn(...args);
    closed.push(once(child, "close"));
    return child;
  };
  syncBuiltinESMExports();
  const run = (input, signal = new AbortController().signal) =>
    runCommand(process.execPath, ["-e", "setTimeout(() => {}, 25)"], input, { cwd: process.cwd(), signal });
  try {
    const circular = {};
    circular.self = circular;
    await assert.rejects(run({ bytes: 64n }), /BigInt/);
    await assert.rejects(run(circular), /circular/);
    await assert.rejects(run({ toJSON() { throw new Error("fixture serialization failure"); } }),
                         /fixture serialization failure/);
    const pending = new AbortController();
    await assert.rejects(run({
      toJSON() {
        pending.abort(new Error("fixture canceled during encoding"));
        return {};
      },
    }, pending.signal), /fixture canceled during encoding/);
    const canceled = new AbortController();
    canceled.abort(new Error("fixture canceled before encoding"));
    await assert.rejects(run({ toJSON() { assert.fail("already canceled input was serialized"); } }, canceled.signal),
                         /fixture canceled before encoding/);
    assert.equal(closed.length, 0, "a locally rejected payload launched a child");
  } finally {
    childProcess.spawn = spawn;
    syncBuiltinESMExports();
    await Promise.all(closed);
  }
});

test("a valid command receives the same JSON line", async () => {
  const input = { text: "Cyrillic: тест. Emoji: 🙂\n" };
  const result = await runCommand(process.execPath,
    ["-e", "process.stdin.on('data', b => process.stdout.write(b));"],
    input, { cwd: process.cwd(), signal: new AbortController().signal });
  assert.deepEqual(result, { code: 0, stdout: JSON.stringify(input) + "\n", stderr: "" });
});
