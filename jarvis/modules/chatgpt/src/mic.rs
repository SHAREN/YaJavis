//! Догнать микрофон после подключения разговора, не трогая речь.
//!
//! Пока звонок поднимается (2–3 с после слова), фраза копится в очереди. Раньше очередь
//! догонялась сжатием времени — речь уходила в модель в 1,5–1,9 раза быстрее, и первую фразу
//! после слова модель не разбирала. Теперь выбрасывается только тишина: длинные паузы
//! укорачиваются до KEEP_PAUSE, а сама речь идёт кадр за кадром как есть. Темп RTP не меняется.
//!
//! Обычный GPT-Live использует прежний порог RMS по очереди. Для Dot это может принять
//! тихую речь за фон: поэтому в режиме Dot сокращаем только длинные серии цифровых нулей,
//! оставляя начало и конец паузы. Даже при ненулевом фоне сохраняем звук ценой задержки.

const FRAME: usize = 320;
const BLOCK: usize = 80;
/// Догоняем, только если в очереди больше этого (30 мс): живой звук не трогаем.
const CATCH_UP_ABOVE: usize = 480;
/// Сколько тишины оставить перед речью и в паузе между словами (40 мс).
const KEEP_PAUSE: usize = 640;
/// Тишина — блок не громче шума очереди ×QUIET_RATIO (по RMS), но не выше QUIET_MAX:
/// тихая речь издалека громче. Ниже QUIET_MIN — тишина всегда (цифровая тишина, очень тихая комната).
const QUIET_RATIO: f64 = 2.5;
const QUIET_MIN: f64 = 24.0;
const QUIET_MAX: f64 = 160.0;

// Dot: не считаем низкий RMS тишиной. Сокращаем только проверенный нулевой PCM.
const DOT_ZERO_EDGE: usize = 300 * 16; // 300 мс с каждой стороны паузы
const DOT_MIN_ZERO_RUN: usize = 800 * 16;
const DOT_MAX_SKIP: usize = 500 * 16; // не более 500 мс за такт

#[derive(Default)]
pub struct MicClock {
    pub skipped_zero_samples: usize,
    /// Порог тишины последнего догоняния (RMS) — для журнала.
    pub quiet_level: f64,
    dot_loss_safe: bool,
    // Уже отправленный нулевой хвост (только реальные отсчёты, без добивки кадра).
    zero_prefix_sent: usize,
}

fn rms(block: &[i16]) -> f64 {
    (block.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / block.len().max(1) as f64).sqrt()
}

/// Порог тишины по очереди: шум — десятая доля самых тихих блоков.
fn quiet_threshold(queue: &[i16]) -> f64 {
    let mut levels: Vec<f64> = queue.chunks_exact(BLOCK).map(rms).collect();
    if levels.is_empty() {
        return QUIET_MIN;
    }
    levels.sort_by(f64::total_cmp);
    let floor = levels[levels.len() / 10];
    (floor * QUIET_RATIO).clamp(QUIET_MIN, QUIET_MAX)
}

fn quiet_lead(queue: &[i16], threshold: f64) -> usize {
    queue
        .chunks_exact(BLOCK)
        .take_while(|b| rms(b) <= threshold)
        .count()
        * BLOCK
}

impl MicClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_rtc(is_dot: bool) -> Self {
        let mut mic = Self::new();
        mic.dot_loss_safe = is_dot;
        mic
    }

    fn dot_zero_skip(&self, queue: &[i16]) -> usize {
        if self.zero_prefix_sent < DOT_ZERO_EDGE {
            return 0;
        }
        // Проверяем только начало ещё не отправленного PCM; никакой пропуск по RMS.
        let zeros = queue
            .iter()
            .take(DOT_ZERO_EDGE + DOT_MAX_SKIP)
            .take_while(|&&sample| sample == 0)
            .count();
        if self.zero_prefix_sent + zeros < DOT_MIN_ZERO_RUN {
            return 0;
        }
        zeros
            .saturating_sub(DOT_ZERO_EDGE)
            .min(DOT_MAX_SKIP)
            .min(queue.len().saturating_sub(CATCH_UP_ABOVE))
    }

    pub fn take(&mut self, queue: &mut Vec<i16>) -> [i16; FRAME] {
        let mut frame = [0; FRAME];
        let mut skip = 0;
        if queue.len() > CATCH_UP_ABOVE {
            if self.dot_loss_safe {
                skip = self.dot_zero_skip(queue);
            } else {
                let threshold = quiet_threshold(queue);
                self.quiet_level = threshold;
                skip = quiet_lead(queue, threshold).saturating_sub(KEEP_PAUSE);
            }
        }
        let count = (queue.len() - skip).min(FRAME);
        frame[..count].copy_from_slice(&queue[skip..skip + count]);
        if self.dot_loss_safe {
            // Недостающие реальные отсчёты и нули заполнения не доказывают паузу.
            self.zero_prefix_sent = if count < FRAME {
                0
            } else {
                let tail = frame.iter().rev().take_while(|&&sample| sample == 0).count();
                if tail == count {
                    (self.zero_prefix_sent + count).min(DOT_MIN_ZERO_RUN)
                } else {
                    tail
                }
            };
        }
        self.skipped_zero_samples += skip;
        queue.drain(..skip + count);
        frame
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
        queue.extend(vec![0i16; 480]); // 30 мс — не трогаем
        queue.extend(voice(1_600));
        let mut mic = MicClock::new();
        let mut out = vec![];
        while !queue.is_empty() {
            out.extend(mic.take(&mut queue));
        }
        // Последний кадр добит нулями до 20 мс.
        assert_eq!(out.len(), (3_200 + KEEP_PAUSE + 3_200 + 480 + 1_600_usize).div_ceil(FRAME) * FRAME);
    }

    fn noise(n: usize, amp: i16) -> Vec<i16> {
        let mut x: u32 = 12345;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((x >> 16) as i16 % (2 * amp + 1)) - amp
            })
            .collect()
    }

    #[test]
    fn room_noise_backlog_catches_up() {
        // 2,5 с шума комнаты, фраза, ещё шум: раньше ничего не выбрасывалось.
        let mut queue = noise(40_000, 40);
        queue.extend(voice(16_000).into_iter().map(|v| v / 13));
        queue.extend(noise(8_000, 40));
        let total = queue.len();
        let mut mic = MicClock::new();
        let mut sent = 0;
        while !queue.is_empty() {
            mic.take(&mut queue);
            sent += FRAME;
        }
        assert!(sent < total - 40_000, "очередь не догналась: отправлено {sent} из {total}");
        assert!(mic.skipped_zero_samples >= 40_000);
    }

    #[test]
    fn quiet_speech_in_noise_is_kept_whole() {
        let speech: Vec<_> = voice(16_000).into_iter().map(|v| v / 13).collect();
        let mut queue = noise(16_000, 40);
        queue.extend(speech.iter().copied());
        let mut mic = MicClock::new();
        let mut out = vec![];
        while !queue.is_empty() {
            out.extend(mic.take(&mut queue));
        }
        let start = out.len() - speech.len();
        assert_eq!(out[start..], speech[..], "тихая речь не тронута");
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
    // Проверяем именно конструктор, используемый RTC-потоком Dot. На каждом такте
    // сверяем удалённые и реально отправленные отсчёты с исходным PCM, без добивки.
    fn dot_tick(
        mic: &mut MicClock,
        queue: &mut Vec<i16>,
        source: &[i16],
        consumed: &mut usize,
        output: &mut Vec<i16>,
    ) {
        let before = queue.len();
        let skipped_before = mic.skipped_zero_samples;
        let frame = mic.take(queue);
        let skipped = mic.skipped_zero_samples - skipped_before;
        let count = before - queue.len() - skipped;
        assert!(skipped <= DOT_MAX_SKIP);
        assert!(source[*consumed..*consumed + skipped].iter().all(|&v| v == 0));
        *consumed += skipped;
        assert_eq!(&frame[..count], &source[*consumed..*consumed + count]);
        assert!(frame[count..].iter().all(|&v| v == 0));
        *consumed += count;
        output.extend_from_slice(&frame[..count]);
    }

    fn drain_dot(source: &[i16]) -> (Vec<i16>, usize) {
        let mut mic = MicClock::for_rtc(true);
        let mut queue = source.to_vec();
        let mut consumed = 0;
        let mut output = Vec::new();
        while !queue.is_empty() {
            dot_tick(&mut mic, &mut queue, source, &mut consumed, &mut output);
        }
        assert_eq!(consumed, source.len());
        (output, mic.skipped_zero_samples)
    }

    #[test]
    fn dot_preserves_extremely_quiet_pcm_at_startup() {
        // RMS заведомо ниже прежних порогов удаления, включая ±1.
        for divisor in [250, 500, 1000, 2500, 5000] {
            let speech: Vec<i16> = voice(16_000).into_iter().map(|v| v / divisor).collect();
            let (output, skipped) = drain_dot(&speech);
            assert_eq!(output, speech, "divisor={divisor}");
            assert_eq!(skipped, 0);
        }
    }

    #[test]
    fn dot_preserves_nonzero_room_noise_and_quiet_speech() {
        let mut source = noise(32_000, 3);
        source.extend(voice(16_000).into_iter().map(|v| v / 1000));
        source.extend(noise(16_000, 40));
        source.extend(voice(3_200).into_iter().map(|v| v / 2500));
        let (output, skipped) = drain_dot(&source);
        assert_eq!(output, source);
        assert_eq!(skipped, 0, "ненулевой фон — не доказанная тишина");
    }

    #[test]
    fn dot_long_digital_pause_keeps_edges_and_word_boundaries() {
        let mut source = vec![0; 32_000];
        let first = vec![1, -2, 3, -4].repeat(800);
        let second = vec![-1, 2, -3, 4].repeat(800);
        source.extend_from_slice(&first);
        source.extend(vec![0; 32_000]);
        source.extend_from_slice(&second);
        source.extend(vec![0; 16_000]);
        let (out, skipped) = drain_dot(&source);
        let first_start = out.iter().position(|&v| v != 0).unwrap();
        assert!(first_start >= 2 * DOT_ZERO_EDGE);
        assert_eq!(&out[first_start..first_start + first.len()], &first);
        let first_end = first_start + first.len();
        let second_start = first_end + out[first_end..].iter().position(|&v| v != 0).unwrap();
        assert!(second_start - first_end >= 2 * DOT_ZERO_EDGE);
        assert_eq!(&out[second_start..second_start + second.len()], &second);
        assert!(out.len() - second_start - second.len() >= 2 * DOT_ZERO_EDGE);
        assert_eq!(out.len() + skipped, source.len());
        assert!(skipped > 32_000);
    }

    #[test]
    fn dot_short_and_interrupted_zero_runs_are_not_shortened() {
        let mut source = vec![-1; 321];
        source.extend(vec![0; DOT_MIN_ZERO_RUN - 16]);
        source.push(1);
        source.extend(vec![0; DOT_MIN_ZERO_RUN - 16]);
        source.extend(vec![1; 319]);
        let (output, skipped) = drain_dot(&source);
        assert_eq!(output, source);
        assert_eq!(skipped, 0);
    }

    #[test]
    fn dot_does_not_count_underrun_padding_as_a_pause() {
        let mut mic = MicClock::for_rtc(true);
        let mut queue = Vec::new();
        for _ in 0..32 {
            assert_eq!(mic.take(&mut queue), [0; FRAME]);
        }
        queue.extend(vec![0; 32_000]);
        queue.push(1);
        mic.take(&mut queue);
        assert_eq!(mic.skipped_zero_samples, 0);
        assert_eq!(queue.len(), 32_001 - FRAME);
    }

    #[test]
    fn dot_realtime_stream_with_no_backlog_never_skips() {
        let mut mic = MicClock::for_rtc(true);
        let mut queue = Vec::new();
        for value in [0, 1, -1, 0] {
            for _ in 0..100 {
                queue.extend([value; FRAME]);
                assert_eq!(mic.take(&mut queue), [value; FRAME]);
                assert!(queue.is_empty());
            }
        }
        assert_eq!(mic.skipped_zero_samples, 0);
    }

    #[test]
    fn dot_streaming_catchup_uses_only_genuine_zero_pause() {
        // 4,6 с уже накопленной очень тихой речи, затем 5 с нулевой паузы,
        // затем новая тихая фраза. Поступление и RTP идут по 20 мс за такт.
        let first_len = 4_600 * 16;
        let pause_len = 5_000 * 16;
        let second_start = first_len + pause_len;
        let mut source = vec![1; first_len];
        source.extend(vec![0; pause_len]);
        source.extend(vec![-2; 16_000]);
        let mut queue = source[..first_len].to_vec();
        let mut supplied = first_len;
        let mut consumed = 0;
        let mut output = Vec::new();
        let mut mic = MicClock::for_rtc(true);
        let mut elapsed_ms = 0;
        let mut second_sent_ms = None;
        while supplied < source.len() || !queue.is_empty() {
            let end = (supplied + FRAME).min(source.len());
            queue.extend_from_slice(&source[supplied..end]);
            supplied = end;
            dot_tick(&mut mic, &mut queue, &source, &mut consumed, &mut output);
            elapsed_ms += 20;
            if consumed > second_start && second_sent_ms.is_none() {
                second_sent_ms = Some(elapsed_ms);
            }
        }
        assert_eq!(output.iter().filter(|&&v| v == 1).count(), first_len);
        assert_eq!(output.iter().filter(|&&v| v == -2).count(), 16_000);
        assert!(mic.skipped_zero_samples >= 4_000 * 16);
        let delay = second_sent_ms.unwrap() - 5_000;
        assert!(delay <= 700, "second phrase latency: {delay}ms");
        println!("zero pause: {}ms removed, next phrase latency {delay}ms", mic.skipped_zero_samples / 16);
    }


    #[test]
    fn dot_uncertain_nonzero_pause_keeps_backlog_instead_of_losing_sound() {
        let first_len = 4_600 * 16;
        let pause_len = 5_000 * 16;
        let second_start = first_len + pause_len;
        let mut source = vec![1; first_len];
        // Nonzero, very quiet background is indistinguishable from weak speech
        // by amplitude alone. Even if it sounds silent, it must be transmitted.
        source.extend(vec![3; pause_len]);
        source.extend(vec![-2; 16_000]);
        let mut queue = source[..first_len].to_vec();
        let mut supplied = first_len;
        let mut consumed = 0;
        let mut output = Vec::new();
        let mut mic = MicClock::for_rtc(true);
        let mut elapsed_ms = 0;
        let mut second_sent_ms = None;
        while supplied < source.len() || !queue.is_empty() {
            let end = (supplied + FRAME).min(source.len());
            queue.extend_from_slice(&source[supplied..end]);
            supplied = end;
            dot_tick(&mut mic, &mut queue, &source, &mut consumed, &mut output);
            elapsed_ms += 20;
            if consumed > second_start && second_sent_ms.is_none() {
                second_sent_ms = Some(elapsed_ms);
            }
        }
        assert_eq!(output, source);
        assert_eq!(mic.skipped_zero_samples, 0);
        let delay = second_sent_ms.unwrap() - 5_000;
        assert!((4_600..=4_620).contains(&delay), "second phrase latency: {delay}ms");
        println!("uncertain nonzero pause: {}ms removed, next phrase latency {delay}ms", mic.skipped_zero_samples / 16);
    }

    #[test]
    fn rtc_non_dot_keeps_legacy_policy() {
        let mut first = noise(16_000, 40);
        first.extend(voice(3_200));
        let mut second = first.clone();
        let mut legacy = MicClock::new();
        let mut rtc = MicClock::for_rtc(false);
        while !first.is_empty() {
            assert_eq!(legacy.take(&mut first), rtc.take(&mut second));
            assert_eq!(first, second);
        }
        assert_eq!(legacy.skipped_zero_samples, rtc.skipped_zero_samples);
        assert_eq!(legacy.quiet_level, rtc.quiet_level);
        assert!(rtc.skipped_zero_samples > 0);
    }

}
