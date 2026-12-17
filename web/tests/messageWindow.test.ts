import { test } from "node:test";
import assert from "node:assert/strict";
import {
  increaseMessageRenderLimit,
  INITIAL_MESSAGE_RENDER_LIMIT,
  MESSAGE_RENDER_BATCH_SIZE,
  messageRenderWindow,
} from "../src/utils/messageWindow.ts";

test("messageRenderWindow mounts only the latest messages in chronological order", () => {
  const messages = Array.from({ length: 125 }, (_, id) => ({ id }));
  const window = messageRenderWindow(messages, INITIAL_MESSAGE_RENDER_LIMIT);

  assert.equal(window.items.length, 50);
  assert.equal(window.hiddenCount, 75);
  assert.equal(window.items[0], messages[75]);
  assert.equal(window.items.at(-1), messages[124]);
  assert.deepEqual(
    window.items.map((message) => message.id),
    Array.from({ length: 50 }, (_, index) => index + 75)
  );
});

test("messageRenderWindow does not hide short streams", () => {
  const messages = [{ id: 1 }, { id: 2 }];
  assert.deepEqual(messageRenderWindow(messages, 50), {
    items: messages,
    hiddenCount: 0,
  });
  assert.deepEqual(messageRenderWindow([], 50), { items: [], hiddenCount: 0 });
});

test("increaseMessageRenderLimit reveals one batch and caps at the stream length", () => {
  assert.equal(increaseMessageRenderLimit(50, 125), 100);
  assert.equal(increaseMessageRenderLimit(100, 125), 125);
  assert.equal(increaseMessageRenderLimit(125, 125), 125);
  assert.equal(MESSAGE_RENDER_BATCH_SIZE, 50);
});

test("a bounded window follows new messages without mounting older history", () => {
  const messages = Array.from({ length: 50 }, (_, id) => ({ id }));
  const next = [...messages, { id: 50 }, { id: 51 }];
  const window = messageRenderWindow(next, 50);

  assert.equal(window.hiddenCount, 2);
  assert.equal(window.items[0], messages[2]);
  assert.deepEqual(window.items.slice(-2).map((message) => message.id), [50, 51]);
});

test("an append synchronously retains the oldest actionable message", async () => {
  // Node resolves solid-js to its non-reactive server build, so load the browser runtime
  // explicitly to observe the same memo and keyed-list updates used by <For>.
  const browserRuntime = "solid-js/dist/solid.js";
  const { createComputed, createMemo, createRoot, createSignal, mapArray } =
    (await import(browserRuntime)) as typeof import("solid-js");

  createRoot((dispose) => {
    const [messages, setMessages] = createSignal([{ id: 1 }, { id: 2 }]);
    const actionableIds = new Set([1]);
    const window = createMemo(() =>
      messageRenderWindow(messages(), 2, actionableIds)
    );
    const cards = mapArray(
      () => window().items,
      (message) => ({ id: message.id })
    );
    const observed: number[][] = [];
    createComputed(() => observed.push(cards().map((card) => card.id)));
    const actionableCard = cards()[0];

    setMessages((current) => [...current, { id: 3 }]);

    assert.deepEqual(observed, [[1, 2], [1, 2, 3]]);
    assert.equal(cards()[0], actionableCard);
    assert.equal(window().hiddenCount, 0);
    dispose();
  });
});

test("show earlier increases from the effective actionable-inclusive window", () => {
  const messages = Array.from({ length: 125 }, (_, id) => ({ id }));
  const actionableIds = new Set([10]);
  const initial = messageRenderWindow(messages, 50, actionableIds);

  assert.equal(initial.hiddenCount, 10);
  assert.equal(initial.items.length, 115);
  const nextLimit = increaseMessageRenderLimit(
    initial.items.length,
    messages.length
  );
  const revealed = messageRenderWindow(messages, nextLimit, actionableIds);

  assert.equal(nextLimit, 125);
  assert.equal(revealed.hiddenCount, 0);
  assert.equal(revealed.items[0], messages[0]);
});
