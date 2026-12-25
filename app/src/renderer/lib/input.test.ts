import { test } from "node:test";
import assert from "node:assert/strict";
import { extractInputs } from "./links.ts";
import { parseTime } from "./format.ts";
import { subtract } from "./coverage.ts";
import { KEY_ACTIONS, keyConflicts } from "./keys.ts";

test("extractInputs: several links on one line are all found; one input stays whole", () => {
  const a = "https://chzzk.naver.com/video/111111";
  const b = "https://vod.sooplive.com/player/222222";
  assert.deepEqual(extractInputs(`${a} ${b}`), [a, b]);
  assert.deepEqual(extractInputs(a), [a]);
  assert.deepEqual(extractInputs("C:\\rec\\my show 1.mp4"), ["C:\\rec\\my show 1.mp4"]);
  assert.deepEqual(extractInputs("15533152"), ["15533152"]);
});

test("parseTime: minutes and seconds stay under 60", () => {
  assert.equal(parseTime("1:02:03"), 3723);
  assert.equal(parseTime("90"), 90);
  assert.equal(parseTime("90:00"), 5400);
  assert.equal(parseTime("1:75"), null);
});

test("subtract: cuts from the middle, the ends, or not at all", () => {
  assert.deepEqual(subtract([[0, 10]], [[2, 4], [9, 12]]), [[0, 2], [4, 9]]);
  assert.deepEqual(subtract([[0, 10]], []), [[0, 10]]);
  assert.deepEqual(subtract([[0, 10]], [[0, 10]]), []);
});

test("keyConflicts: none by default; review and talk may share a key, review and play may not", () => {
  assert.deepEqual(KEY_ACTIONS.flatMap((a) => keyConflicts(a, {})), []);
  const of = (id: string, scope: string, km: Record<string, string>) => keyConflicts(KEY_ACTIONS.find((a) => a.id === id && a.scope === scope)!, km).map((a) => a.id);
  assert.deepEqual(of("song.title", "review", { "review:song.title": "V" }), ["video.here"]);
  assert.deepEqual(of("song.title", "review", { "review:song.title": "Q" }), []);
});
