import assert from "node:assert/strict";
import { test } from "node:test";
import { createHooks } from "../hooks.mjs";

test("composed hook handlers freeze shared messages once without weakening their view", async () => {
  const hooks = createHooks();
  const messages = Array.from({ length: 256 }, (_, index) => ({
    id: `message-${index}`,
    parts: [{ type: "text", text: `Fixture message ${index}` }],
  }));
  // One ported handler supplies a visible history and references it again
  // in its report metadata. The next handler gets an immutable snapshot.
  hooks.api.on("before_context", () => ({
    action: "context_preparation",
    output: { messages, changed: true, metadata: {
      visible: messages, lastCheckpoint: { messages }, current: { messages },
    } },
  }));
  let observed = false;
  hooks.api.on("before_context", ({ output }) => {
    observed = true;
    assert.equal(output.messages, output.metadata.visible);
    assert.equal(output.messages, output.metadata.lastCheckpoint.messages);
    assert.equal(output.messages, output.metadata.current.messages);
    assert.ok(Object.isFrozen(output.messages[0].parts[0]));
    assert.throws(() => { output.messages[0].parts[0].text = "mutated"; }, TypeError);
  });
  const originalFreeze = Object.freeze;
  let freezes = 0;
  Object.freeze = (value) => {
    if (value?.id?.startsWith("message-")) freezes += 1;
    return originalFreeze(value);
  };
  let result;
  try {
    result = await hooks.invoke({
      event: { event: "before_context", output: { messages: [], changed: false } },
      cwd: process.cwd(), attribution: {}, conversation: null,
    }, new AbortController().signal);
  } finally {
    Object.freeze = originalFreeze;
  }
  assert.ok(observed);
  assert.equal(result.result.output.messages[0].parts[0].text, "Fixture message 0");
  assert.equal(Object.isFrozen(messages), false);
  assert.equal(freezes, messages.length, "same detached message frozen through aliases");
});
