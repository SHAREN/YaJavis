// Имена «Алиса» и «Яндекс» распознают отдельные слушатели. Чувствительность
// Джарвиса относится к его модели и обученным словам всех ассистентов.
export function wakeDetectorKinds(profiles = [], training = false) {
  const words = profiles.flatMap((profile) => Array.isArray(profile.wake_words)
    ? profile.wake_words : [profile.wake_word]);
  const jarvis = words.includes("jarvis");
  const custom = training && words.some((word) => typeof word === "string" && word.startsWith("profile:"));
  return { jarvis, detector: jarvis || custom };
}
