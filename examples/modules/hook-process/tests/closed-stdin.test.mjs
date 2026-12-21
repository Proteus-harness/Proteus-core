import assert from "node:assert/strict";
import { test } from "node:test";
import { runCommand } from "../command.mjs";

const payload = { text: "x".repeat(900_000) };
const run = (body, signal = new AbortController().signal) =>
  runCommand(process.execPath, ["-e", body], payload, { cwd: process.cwd(), signal });

test("a no-input hook can return an explicit decision without consuming stdin",
     { skip: process.platform === "win32" }, async () => {
  for (const [code, result] of [[0, '{"continue":true}'], [2, 'synthetic blocking decision']]) {
    const output = await run(
      "require('node:fs').closeSync(0);"
      + "setTimeout(() => {"
      + (code === 0 ? "process.stdout.write(" : "process.stderr.write(")
      + JSON.stringify(result) + ");"
      + "process.exitCode = " + code + ";}, 20);"
    );
    assert.deepEqual(output, { code, stdout: code === 0 ? result : "", stderr: code === 2 ? result : "" });
  }
});

test("a hook that consumes stdin still receives the whole JSON input", async () => {
  const output = await run(
    "process.stdin.setEncoding('utf8');"
    + "let body=''; process.stdin.on('data', chunk => body += chunk);"
    + "process.stdin.on('end', () => process.stdout.write(String(JSON.parse(body).text.length)));"
  );
  assert.deepEqual(output, { code: 0, stdout: "900000", stderr: "" });
});

test("closed stdin does not override abort and output bounds",
     { skip: process.platform === "win32" }, async () => {
  const controller = new AbortController();
  const pending = run("require('node:fs').closeSync(0); setInterval(() => {}, 1000);", controller.signal);
  const deadline = setTimeout(() => controller.abort(new Error("fixture cancellation")), 80);
  try { await assert.rejects(pending, /fixture cancellation/); }
  finally { clearTimeout(deadline); }
  await assert.rejects(run(
    "require('node:fs').closeSync(0);"
    + "process.stdout.write('x'.repeat(1_048_577));"
  ), /output exceeds 1 MiB/);
});
