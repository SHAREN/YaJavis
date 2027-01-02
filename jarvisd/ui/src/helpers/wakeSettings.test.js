import test from "node:test";
import assert from "node:assert/strict";
import { wakeDetectorKinds } from "./wakeSettings.js";

test("штатные имена не используют чувствительность модели Джарвиса", () => {
  assert.deepEqual(wakeDetectorKinds([{ wake_words: ["alice"] }, { wake_words: ["yandex"] }], true),
    { jarvis: false, detector: false });
  assert.deepEqual(wakeDetectorKinds([], true), { jarvis: false, detector: false });
});

test("слова разных ассистентов и обучение определяют доступность модели", () => {
  const profiles = [{ wake_words: ["alice", "profile:abc"] }, { wake_words: ["jarvis"] }];
  assert.deepEqual(wakeDetectorKinds(profiles, false), { jarvis: true, detector: true });
  assert.deepEqual(wakeDetectorKinds(profiles.slice(0, 1), false), { jarvis: false, detector: false });
  assert.deepEqual(wakeDetectorKinds(profiles.slice(0, 1), true), { jarvis: false, detector: true });
  assert.deepEqual(wakeDetectorKinds([{ wake_word: "jarvis" }], false), { jarvis: true, detector: true });
});
