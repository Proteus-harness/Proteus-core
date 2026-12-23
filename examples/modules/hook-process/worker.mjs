#!/usr/bin/env node
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { Console } from "node:console";
import { createHooks } from "./hooks.mjs";
import { hostId, nonblank, object } from "./validation.mjs";

// A transplanted console.log must not corrupt the component's JSON-lines stdout.
globalThis.console = new Console({ stdout: process.stderr, stderr: process.stderr });
const encode = (frame) => `${JSON.stringify({ jsonrpc: "2.0", ...frame })}\n`;
const send = (frame) => {
  if (!outputClosed) return process.stdout.write(encode(frame));
};
function terminal(id, body, fallback) {
  if (outputClosed) return;
  let encoded;
  try {
    encoded = encode({ id, ...body });
  } catch {
    // Serialization fails before anything goes to the reply pipe.
    encoded = encode({ id, error: fallback });
  }
  return process.stdout.write(encoded);
}
const error = (id, code, message, data) => terminal(
  id, { error: { code, message, ...(data === undefined ? {} : { data }) } }, { code, message },
);
const active = new Map();
const exports = new Map();
const pending = new Map();
const canceledCallbacks = new Set();
let callbackSequence = 0;
let generation;
let ready = false;
let outputClosed = false;

function stopActive(reason) {
  for (const { controller } of active.values()) controller.abort(reason);
}

// Accepted hooks must get a stop signal even if the reply pipe is lost
// while stdin is still open.
process.stdout.on("error", (failure) => {
  if (outputClosed) return;
  outputClosed = true;
  process.exitCode ||= 1;
  stopActive(new Error("component stdout failed", { cause: failure }));
  process.stdin.destroy();
});

async function initialize(request) {
  object(request.params, ["protocol_version", "component_id", "exports"], ["_meta"], "initialize");
  const params = request.params;
  if ("_meta" in params && (!params._meta || typeof params._meta !== "object" || Array.isArray(params._meta) ||
    Object.keys(params._meta).some((key) => !/^[^/\s]+\/[^\s]+$/.test(key)))) throw new Error("invalid _meta");
  if (params.protocol_version !== "proteus.component/v1") throw new Error("only component protocol v1 is supported");
  nonblank(params.component_id, "component id");
  if (!Array.isArray(params.exports) || !params.exports.length) throw new Error("at least one hook export is required");
  generation = /^h:(0|[1-9]\d*):0$/.exec(request.id)?.[1];
  if (generation === undefined) throw new Error("initialize requires h:<generation>:0 id");
  const manifest = [];
  for (const binding of params.exports) {
    object(binding, ["slot", "module_id", "contract_version", "composition", "module_config", "host_features"], [], "export binding");
    if (binding.slot !== "hook" || binding.contract_version !== "v1" || binding.composition !== "ordered_many") {
      throw new Error("worker supports only hook/v1 ordered_many exports");
    }
    nonblank(binding.module_id, "module id");
    if (exports.has(binding.module_id)) throw new Error("duplicate export module id");
    if (!Array.isArray(binding.host_features) || binding.host_features.some((feature) => typeof feature !== "string" || !feature.trim()) ||
      new Set(binding.host_features).size !== binding.host_features.length) throw new Error("invalid host features");
    const config = object(binding.module_config, ["entry"], ["settings"], "hook module config");
    nonblank(config.entry, "hook entry");
    const hooks = createHooks(config.settings === undefined ? {} : config.settings);
    const extension = await import(pathToFileURL(resolve(config.entry)).href);
    if (typeof extension.default !== "function") throw new Error("hook entry must export a default setup function");
    await extension.default(hooks.api);
    hooks.seal();
    exports.set(binding.module_id, hooks);
    manifest.push({ slot: "hook", module_id: binding.module_id, contract_version: "v1", composition: "ordered_many", module_features: [], config_schema: null });
  }
  ready = true;
  send({ id: request.id, result: { protocol_version: "proteus.component/v1", component_id: params.component_id, exports: manifest } });
}

function cancel(request) {
  object(request, ["jsonrpc", "method", "params"], [], "cancel notification");
  object(request.params, ["invocation_id", "cause"], [], "cancel params");
  hostId(request.params.invocation_id, generation);
  if (!["user", "timeout", "shutdown"].includes(request.params.cause)) throw new Error("invalid cancel cause");
  active.get(request.params.invocation_id)?.controller.abort(new Error(`hook canceled: ${request.params.cause}`));
}

function callback(invocationId, signal, method, params) {
  signal.throwIfAborted();
  const id = `m:${generation}:${++callbackSequence}`;
  return new Promise((resolve, reject) => {
    const canceled = () => { pending.delete(id); canceledCallbacks.add(id); reject(signal.reason); };
    signal.addEventListener("abort", canceled, { once: true });
    pending.set(id, { resolve, reject, cleanup: () => signal.removeEventListener("abort", canceled) });
    try {
      send({ id, method, params: { invocation_id: invocationId, params } });
    } catch (failure) {
      pending.delete(id);
      signal.removeEventListener("abort", canceled);
      reject(failure);
    }
  });
}
function settleCallback(frame) {
  object(frame, ["jsonrpc", "id", "result" in frame ? "result" : "error"], [], "callback response");
  if (!new RegExp(`^m:${generation}:[1-9]\\d*$`).test(frame.id)) throw new Error("invalid callback response id");
  if (canceledCallbacks.delete(frame.id)) return;
  const waiter = pending.get(frame.id);
  if (!waiter) throw new Error("unmatched callback response");
  pending.delete(frame.id);
  waiter.cleanup();
  if (frame.error) {
    const failure = new Error(frame.error.message);
    if ("data" in frame.error) failure.data = structuredClone(frame.error.data);
    waiter.reject(failure);
  } else waiter.resolve(frame.result);
}

function invoke(request) {
  hostId(request.id, generation);
  if (request.method !== "hook.invoke") throw new Error("unsupported hook method");
  if (active.has(request.id)) throw new Error("duplicate active invocation id");
  const params = object(request.params, ["export", "lineage", "params"], [], "invocation");
  object(params.export, ["slot", "module_id"], [], "export ref");
  const hooks = params.export.slot === "hook" && exports.get(params.export.module_id);
  if (!hooks) throw new Error("invocation targets an unconfigured export");
  const lineage = object(params.lineage, ["root_invocation_id", "parent_invocation_id", "depth"], [], "lineage");
  hostId(lineage.root_invocation_id, generation);
  if (!Number.isSafeInteger(lineage.depth) || lineage.depth < 0) throw new Error("invalid lineage depth");
  if (lineage.depth === 0) {
    if (lineage.root_invocation_id !== request.id || lineage.parent_invocation_id !== null) throw new Error("invalid root lineage");
  } else {
    hostId(lineage.parent_invocation_id, generation);
    const parent = active.get(lineage.parent_invocation_id);
    if (!parent || lineage.root_invocation_id !== parent.lineage.root_invocation_id || lineage.depth !== parent.lineage.depth + 1) {
      throw new Error("lineage parent is not active in this component");
    }
  }
  const controller = new AbortController();
  active.set(request.id, { controller, lineage });
  // Keep reading stdin while each invocation awaits its own handlers.
  Promise.resolve().then(() => hooks.invoke(params.params, controller.signal, (method, params) => callback(request.id, controller.signal, method, params))).then(
    (result) => terminal(request.id, { result }, { code: -32000, message: "hook result is not JSON-serializable" }),
    (failure) => error(request.id, controller.signal.aborted ? -32800 : -32000, String(failure?.message ?? failure), failure?.data),
  ).finally(() => active.delete(request.id));
}

// Component frames end only at LF. U+2028 and U+2029 can occur inside
// a valid JSON string and must not be treated as transport delimiters.
async function* frameLines(input) {
  const pieces = [];
  for await (const chunk of input.setEncoding("utf8")) {
    let start = 0;
    for (let end = chunk.indexOf("\n"); end !== -1; end = chunk.indexOf("\n", start)) {
      const suffix = chunk.slice(start, end);
      let line = suffix;
      if (pieces.length) {
        pieces.push(suffix);
        line = pieces.join("");
        pieces.length = 0;
      }
      yield line.endsWith("\r") ? line.slice(0, -1) : line;
      start = end + 1;
    }
    if (start < chunk.length) pieces.push(chunk.slice(start));
  }
  if (pieces.length) {
    const line = pieces.join("");
    yield line.endsWith("\r") ? line.slice(0, -1) : line;
  }
}

try {
  for await (const line of frameLines(process.stdin)) {
    if (outputClosed) break;
    let request;
    try {
      request = JSON.parse(line);
      if (request.jsonrpc !== "2.0") throw new Error("jsonrpc must be 2.0");
      if (ready && ("result" in request || "error" in request)) {
        settleCallback(request);
        continue;
      }
      if (ready && request.method === "$/cancelRequest") {
        cancel(request);
        continue;
      }
      object(request, ["jsonrpc", "id", "method", "params"], [], "request");
      if (!ready) {
        if (request.method !== "initialize") throw new Error("first request must be initialize");
        await initialize(request);
      } else invoke(request);
    } catch (failure) {
      if (typeof request?.id === "string") {
        const message = failure?.message ?? failure ?? "hook worker request failed without a reason";
        error(request.id, -32602, String(message));
      } else console.error(failure);
      if (!ready || typeof request?.id !== "string") {
        process.exitCode = 1;
        break;
      }
    }
  }
} catch (failure) {
  if (!outputClosed) throw failure;
} finally {
  stopActive(new Error("component stdin closed"));
}
