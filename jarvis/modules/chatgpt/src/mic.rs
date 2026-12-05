//! Догнать микрофон после подключения разговора, не трогая речь.
//!
//! Пока звонок поднимается (1–1,5 с после слова), фраза копится в очереди. Раньше очередь
//! догонялась сжатием времени — речь уходила в модель в 1,5–1,9 раза быстрее, и первую фразу
//! после слова модель не разбирала. Теперь выбрасывается только тишина: длинные паузы
//! укорачиваются до KEEP_PAUSE, а сама речь идёт кадр за кадром как есть. Темп RTP не меняется.

const FRAME: usize = 320;
const BLOCK: usize = 80;
/// Догоняем, только если в очереди больше этого (60 мс): живой звук не трогаем.
const CATCH_UP_ABOVE: usize = 960;
/// Сколько тишины оставить перед речью и в паузе между словами (100 мс).
const KEEP_PAUSE: usize = 1_600;
/// Блок тише этого — тишина (выход Yandex VQE уже без шума и эха).
const QUIET_AMP: u16 = 80;
/// Conservative VQE silence threshold: preserve weak speech, only trim sustained near-zero input.
pub const NATIVE_QUIET_AMP: u16 = 16;
const OVERLAP: usize = 80;
const NATIVE_KEEP_PAUSE: usize = 4_800; // 300ms, including internal turn pauses
const NATIVE_MIN_BACKLOG: usize = 5_760; // 360ms

/// Native capture can accumulate a question followed by silence before the
/// transport drains the queue. Look through the entire backlog, not just its
/// head. Remove only complete, strictly quiet blocks, keeping both edges of
/// each pause. Never resample or drop a voiced block, and never touch live audio.
pub fn compact_native_queue(queue: &mut Vec<i16>) -> usize {
    if queue.len() < NATIVE_MIN_BACKLOG { return 0; }
    let mut budget = (queue.len().saturating_sub(NATIVE_KEEP_PAUSE) / BLOCK) * BLOCK;
    let mut skipped = 0;
    let mut at = 0;
    while at + BLOCK <= queue.len() && budget >= BLOCK {
        if queue[at..at + BLOCK].iter().any(|v| v.unsigned_abs() > NATIVE_QUIET_AMP) {
            at += BLOCK;
            continue;
        }
        let start = at;
        while at + BLOCK <= queue.len() && queue[at..at+BLOCK].iter().all(|v| v.unsigned_abs() <= NATIVE_QUIET_AMP) { at += BLOCK; }
        let run = at - start;
        let remove = run.saturating_sub(NATIVE_KEEP_PAUSE).min(budget);
        if remove >= BLOCK {
            let cut = start + NATIVE_KEEP_PAUSE / 2;
            queue.drain(cut..cut+remove);
            at -= remove;
            budget -= remove;
            skipped += remove;
        }
    }
    skipped
}

pub struct MicClock {
    pub skipped_zero_samples: usize,
    continuation: Option<[i16; OVERLAP]>,
    quiet_amp: u16,
    native: bool,
}

impl Default for MicClock {
    fn default() -> Self {
        Self::new()
    }
}

fn quiet_lead(queue: &[i16], quiet_amp: u16) -> usize {
    queue
        .chunks_exact(BLOCK)
        .take_while(|b| b.iter().all(|v| v.unsigned_abs() <= quiet_amp))
        .count()
        * BLOCK
}

impl MicClock {
    pub fn new() -> Self {
        Self { skipped_zero_samples: 0, continuation: None, quiet_amp: QUIET_AMP, native: false }
    }

    pub fn native_catchup() -> Self {
        Self { skipped_zero_samples: 0, continuation: None, quiet_amp: NATIVE_QUIET_AMP, native: true }
    }

    #[cfg(test)]
    pub fn take(&mut self, queue: &mut Vec<i16>) -> [i16; FRAME] {
        self.take_with_count(queue).0
    }

    pub fn take_with_count(&mut self, queue: &mut Vec<i16>) -> ([i16; FRAME], usize) {
        let mut frame = [0; FRAME];
        let mut skip = 0;
        if self.native {
            compact_native_queue(queue);
        } else if queue.len() > CATCH_UP_ABOVE {
            skip = quiet_lead(queue, self.quiet_amp).saturating_sub(KEEP_PAUSE);
        }
        let count = (queue.len() - skip).min(FRAME);
        frame[..count].copy_from_slice(&queue[skip..skip + count]);
        self.skipped_zero_samples += skip;
        // Стык двух кусков тишины сглаживаем, чтобы не было щелчка.
        if skip > 0 && let Some(previous) = self.continuation.as_ref() {
            for i in 0..OVERLAP.min(count) {
                let n = i as i32;
                frame[i] = ((i32::from(previous[i]) * (OVERLAP as i32 - n) + i32::from(frame[i]) * n) / OVERLAP as i32) as i16;
            }
        }
        let consumed = skip + count;
        self.continuation = queue.get(consumed..consumed + OVERLAP).and_then(|next| next.try_into().ok());
        queue.drain(..consumed);
        (frame, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(n: usize) -> Vec<i16> {
        (0..n).map(|i| ((i as f64 * std::f64::consts::TAU / 80.0).sin() * 5000.0) as i16).collect()
    }

    #[test]
    fn buffered_speech_is_sent_unchanged() {
        let speech = voice(32_000);
        let mut queue = speech.clone();
        let mut mic = MicClock::new();
        for i in 0..100 {
            let frame = mic.take(&mut queue);
            assert_eq!(frame[..], speech[i * FRAME..(i + 1) * FRAME], "кадр {i}");
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn quiet_first_phrase_survives_connection_backlog() {
        let speech: Vec<_> = voice(16_000).into_iter().map(|v| v / 13).collect();
        let mut queue = speech.clone();
        let mut mic = MicClock::new();
        for expected in speech.chunks_exact(FRAME) {
            assert_eq!(&mic.take(&mut queue)[..], expected);
        }
    }

    #[test]
    fn leading_silence_shrinks_to_a_short_pause() {
        let mut queue = vec![0i16; 16_000];
        queue.extend(voice(3_200));
        let mut mic = MicClock::new();
        let mut out = vec![];
        while !queue.is_empty() {
            out.extend(mic.take(&mut queue));
        }
        let first_loud = out.iter().position(|v| *v != 0).unwrap();
        assert!(first_loud <= KEEP_PAUSE + BLOCK, "тишины перед речью осталось {first_loud}");
        let speech = voice(3_200);
        let start = out.len() - 3_200;
        assert_eq!(out[start..], speech[..], "речь не тронута");
    }

    #[test]
    fn long_pause_between_words_shrinks_short_pause_stays() {
        let mut queue = voice(3_200);
        queue.extend(vec![0i16; 9_600]); // 600 мс
        queue.extend(voice(3_200));
        queue.extend(vec![0i16; 800]); // 50 мс — не трогаем
        queue.extend(voice(1_600));
        let mut mic = MicClock::new();
        let mut out = vec![];
        while !queue.is_empty() {
            out.extend(mic.take(&mut queue));
        }
        // Последний кадр добит нулями до 20 мс.
        assert_eq!(out.len(), (3_200 + KEEP_PAUSE + 3_200 + 800 + 1_600_usize).div_ceil(FRAME) * FRAME);
    }

    #[test]
    fn live_audio_is_never_skipped() {
        let mut mic = MicClock::new();
        let mut live = vec![0i16; 320];
        assert_eq!(mic.take(&mut live), [0; FRAME]);
        assert!(live.is_empty());
        let mut small = vec![0i16; CATCH_UP_ABOVE];
        mic.take(&mut small);
        assert_eq!(small.len(), CATCH_UP_ABOVE - FRAME);
    }

    #[test]
    fn native_catchup_trims_near_zero_noise_but_preserves_quiet_speech() {
        let speech: Vec<i16> = voice(4800).into_iter().map(|v| v / 80).collect();
        let mut queue = vec![8i16; 32000];
        queue.extend_from_slice(&speech);
        let mut clock = MicClock::native_catchup();
        let mut out = Vec::new();
        while !queue.is_empty() { out.extend(clock.take(&mut queue)); }
        assert_eq!(&out[..4800], &[8;4800]);
        assert_eq!(&out[4800..4800+speech.len()], &speech);
        assert_eq!(out.len(), 9600);
    }

    #[test]
    fn native_compacts_silence_behind_queued_speech_immediately() {
        let first = vec![48i16; 6400];
        let second = vec![-63i16; 4800];
        let mut queue = first.clone();
        queue.extend([8; 16000]);
        queue.extend_from_slice(&second);
        queue.extend([0; 12800]);
        let mut expected = first;
        expected.extend([8; 4800]);
        expected.extend_from_slice(&second);
        expected.extend([0; 4800]);
        assert_eq!(compact_native_queue(&mut queue), 19200);
        assert_eq!(queue, expected);
        assert_eq!(compact_native_queue(&mut queue), 0);
    }

    #[test]
    fn native_compaction_preserves_short_pauses_and_low_level_speech() {
        let speech: Vec<i16> = voice(9600).into_iter().map(|v| v/80).collect();
        let mut queue = vec![9i16; 1600];
        queue.extend_from_slice(&speech);
        queue.extend([0; 3200]);
        queue.extend_from_slice(&speech);
        let expected = queue.clone();
        assert_eq!(compact_native_queue(&mut queue),0);
        assert_eq!(queue,expected);
        let mut live=vec![0;4800];
        assert_eq!(compact_native_queue(&mut live),0);
        assert_eq!(live.len(),4800);
    }

    #[test]
    fn counts_real_capture_even_when_samples_are_zero() {
        let mut queue = vec![0; 100];
        let mut mic = MicClock::native_catchup();
        let (frame, captured) = mic.take_with_count(&mut queue);
        assert_eq!(frame, [0; FRAME]);
        assert_eq!(captured, 100);
        assert_eq!(mic.take_with_count(&mut queue).1, 0);
    }

    #[test]
    fn native_rtp_catchup_keeps_signal_below_the_classic_noise_threshold() {
        let mut queue = vec![0i16; 9600];
        let speech: Vec<i16> = voice(4800).into_iter().map(|sample| sample / 80).collect();
        queue.extend_from_slice(&speech);
        let mut mic = MicClock::native_catchup();
        let mut decoded = Vec::new();
        while !queue.is_empty() {
            decoded.extend(mic.take(&mut queue));
        }
        assert_eq!(&decoded[..4800], &vec![0; 4800]);
        assert_eq!(&decoded[4800..4800 + speech.len()], speech);
    }
}
