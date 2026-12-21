import { isDeepStrictEqual } from "node:util";
import { frozenCopy, nonblank, object } from "./validation.mjs";

const events = new Set(["turn_started", "before_tool_selection", "before_context", "before_model", "before_tool", "after_tool", "before_stop", "turn_settled"]);

function responseFor(event, raw) {
  const response = raw === undefined ? { action: "continue" } : raw;
  const fields = {
    continue: [], tool_selection: ["output"], context_preparation: ["output"], model_context: ["messages", "instructions"],
    block_tool: ["reason"], tool_output: ["output"], tool_arguments: ["args"], continue_turn: ["reason"],
  }[response?.action];
  if (!fields) throw new Error("unsupported hook action");
  object(response, ["action", ...fields], [], "hook response");
  const permitted = { tool_selection: "before_tool_selection", context_preparation: "before_context", model_context: "before_model", block_tool: "before_tool", tool_output: "after_tool", tool_arguments: "before_tool", continue_turn: "before_stop" };
  if (response.action !== "continue" && permitted[response.action] !== event.event) {
    throw new Error(`action ${response.action} is not allowed for ${event.event}`);
  }
  if (["block_tool", "continue_turn"].includes(response.action)) nonblank(response.reason, "block reason");
  if (response.action === "tool_output" && typeof response.output !== "string") {
    throw new Error("tool output must be a string");
  }
  if (response.action === "model_context" &&
      (!Array.isArray(response.messages) || !Array.isArray(response.instructions))) {
    throw new Error("model context requires messages and instructions arrays");
  }
  if (response.action === "context_preparation" &&
      (!response.output || !Array.isArray(response.output.messages) || typeof response.output.changed !== "boolean")) {
    throw new Error("context preparation requires a typed output candidate");
  }
  if (response.action === "tool_selection") {
    object(response.output, ["tools", "metadata"], [], "tool selection output");
    if (!Array.isArray(response.output.tools)) throw new Error("tool selection requires tools array");
    const preceding = new Map(event.output.tools.map((tool) => [tool.name, tool]));
    const seen = new Set();
    for (const tool of response.output.tools) {
      if (seen.has(tool.name) || !preceding.has(tool.name) || !isDeepStrictEqual(tool, preceding.get(tool.name))) {
        throw new Error("tool selection must narrow or reorder unchanged preceding tools");
      }
      seen.add(tool.name);
    }
  }
  return structuredClone(response);
}

/** Registration order composes contributions inside this one hook export. */
export function createHooks(settings = {}) {
  if (!settings || typeof settings !== "object" || Array.isArray(settings)) {
    throw new Error("hook settings must be an object");
  }
  const registrations = new Map();
  let sealed = false;
  const api = Object.freeze({
    config: frozenCopy(settings),
    on(event, handler, options = {}) {
      if (sealed) throw new Error("register hooks only during setup");
      if (!events.has(event)) throw new Error(`unsupported hook event: ${event}`);
      if (typeof handler !== "function") throw new Error("hook handler must be a function");
      object(options, [], ["tools"], "hook options");
      if (options.tools !== undefined &&
          (!["before_tool", "after_tool"].includes(event) || !Array.isArray(options.tools) ||
           options.tools.length === 0 || options.tools.some((name) => typeof name !== "string" || !name.trim()))) {
        throw new Error("tools must be a nonempty list of exact tool names on a tool event");
      }
      const entry = { handler, tools: options.tools && new Set(options.tools) };
      const handlers = registrations.get(event);
      if (handlers) handlers.push(entry);
      else registrations.set(event, [entry]);
    },
  });
  return {
    api,
    seal() { sealed = true; },
    async invoke(input, signal, callback) {
      object(input, ["event", "attribution", "cwd", "conversation"], [], "HookInput");
      if (!events.has(input.event?.event)) throw new Error("unsupported canonical hook event");
      nonblank(input.cwd, "cwd");
      const handlers = registrations.get(input.event.event);
      if (!handlers) return { result: { action: "continue" } };
      // The worker owns this decoded wire event. Each handler still sees
      // its own frozen copy; changes replace just the affected branch.
      let event = input.event;
      let final = { action: "continue" };
      let ctx;
      for (const registration of handlers) {
        if (registration.tools && !registration.tools.has(event.call.name)) continue;
        signal.throwIfAborted();
        // Filtered-out tool calls do not need a copy of the conversation.
        ctx ??= Object.freeze({
          cwd: input.cwd, attribution: frozenCopy(input.attribution),
          config: api.config, signal,
          completeModel: (request) => callback("host.model.complete", { request }),
          estimateModelInput: (request) => callback("host.model.estimate_input", request),
          executeTool: (call) => callback("host.tools.execute", { call }),
          conversation: frozenCopy(input.conversation),
        });
        const result = await registration.handler(frozenCopy(event), ctx);
        signal.throwIfAborted();
        const response = responseFor(event, result);
        if (response.action === "continue") continue;
        final = response;
        if (["block_tool", "continue_turn"].includes(response.action)) break;
        if (["context_preparation", "tool_selection"].includes(response.action)) {
          event = { ...event, output: response.output };
        }
        if (response.action === "tool_arguments") {
          event = { ...event, call: { ...event.call, args: response.args, raw_arguments: null } };
        }
        if (response.action === "tool_output") {
          event = { ...event, result: { ...event.result, output: response.output } };
        }
        if (response.action === "model_context") {
          event = { ...event, request: { ...event.request, messages: response.messages, instructions: response.instructions } };
        }
      }
      // The host validates canonical model identities/capabilities after this export.
      return { result: final };
    },
  };
}
