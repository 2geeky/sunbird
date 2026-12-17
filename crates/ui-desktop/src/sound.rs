//! Short generated cues, with no downloaded audio or system volume changes.

const RATE: u32 = 24_000;

pub fn wave(queue: bool) -> Vec<u8> {
   let notes: &[f64] = if queue { &[523.25, 659.25, 783.99] } else { &[659.25] };
   let note_samples = RATE / 10;
   let gap_samples = RATE / 20;
   let mut pcm = Vec::new();
   for &frequency in notes {
      for i in 0..note_samples {
         let edge = f64::from(i.min(note_samples - 1 - i).min(RATE / 100))
            / f64::from(RATE / 100);
         let phase = f64::from(i) * frequency * std::f64::consts::TAU / f64::from(RATE);
         #[expect(clippy::cast_possible_truncation, reason = "a sine bounded to 12 percent of i16")]
         let sample = (phase.sin() * edge * 0.12 * f64::from(i16::MAX)) as i16;
         pcm.extend_from_slice(&sample.to_le_bytes());
      }
      pcm.resize(pcm.len() + gap_samples as usize * 2, 0);
   }
   let length = u32::try_from(pcm.len()).expect("three short cues fit in a WAV");
   let mut wave = Vec::with_capacity(44 + pcm.len());
   wave.extend_from_slice(b"RIFF");
   wave.extend_from_slice(&(36 + length).to_le_bytes());
   wave.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
   wave.extend_from_slice(&RATE.to_le_bytes());
   wave.extend_from_slice(&(RATE * 2).to_le_bytes());
   wave.extend_from_slice(b"\x02\0\x10\0data");
   wave.extend_from_slice(&length.to_le_bytes());
   wave.extend_from_slice(&pcm);
   wave
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn cues_have_valid_lengths_and_soft_edges() {
      for queue in [false, true] {
         let wave = wave(queue);
         assert_eq!(&wave[..4], b"RIFF");
         assert_eq!(&wave[8..16], b"WAVEfmt ");
         assert_eq!(&wave[36..40], b"data");
         assert_eq!(u32::from_le_bytes(wave[40..44].try_into().unwrap()) as usize, wave.len() - 44);
         let samples = wave[44..].chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
         assert_eq!(samples[0], 0);
         assert_eq!(samples.last(), Some(&0));
         assert!(samples.iter().all(|sample| sample.unsigned_abs() <= 3933));
         assert_eq!(samples.len(), if queue { 10_800 } else { 3_600 });
      }
   }
}
