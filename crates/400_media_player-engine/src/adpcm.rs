//! Block ADPCM as stored in WAV and AVI: IMA/DVI (`0x0011`) and Microsoft (`0x0002`).
//!
//! Both are made of independent blocks of `block_align` bytes, each starting with the state of the predictor
//! of every channel. A packet is made of whole blocks and a block yields a fixed number of sample frames, so
//! the timeline of a file is exact and a seek can start at any block.
//!
//! The arithmetic follows FFmpeg's decoders (which VLC uses): IMA multiplies `(2·delta + 1)·step` rather than
//! adding the shifted steps of the reference code, which differ by one level now and then.

const IMA_STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337,
    371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484,
    7132, 7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const IMA_INDEX: [i32; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];

const MS_ADAPT: [i32; 16] = [230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230];
const MS_COEF1: [i32; 7] = [256, 512, 0, 192, 240, 460, 392];
const MS_COEF2: [i32; 7] = [0, -256, 0, 64, 0, -208, -232];

/// Sample frames in one block, `None` for a block size that cannot hold a block of the codec.
pub(crate) fn samples_per_block(codec: &str, block_align: usize, channels: usize) -> Option<usize> {
    if channels == 0 {
        return None;
    }
    match codec {
        // A 4-byte header per channel (the first sample), then eight samples per 4 bytes per channel.
        "adpcm_ima_wav" => {
            let hdr = 4usize.checked_mul(channels)?;
            (block_align > hdr).then(|| 1 + (block_align - hdr) / hdr * 8)
        }
        // A 7-byte header per channel (two samples), then two samples per byte shared by the channels.
        "adpcm_ms" => {
            let hdr = 7usize.checked_mul(channels)?;
            (block_align > hdr).then(|| 2 + (block_align - hdr).saturating_mul(2) / channels)
        }
        _ => None,
    }
}

/// Decodes whole blocks (a trailing partial block is decoded as far as it goes) into interleaved samples in
/// -1..1. `extra` is the codec's extension of the WAV `fmt ` chunk (the predictor coefficients of Microsoft
/// ADPCM follow `wSamplesPerBlock` and `wNumCoef`).
pub(crate) fn decode(codec: &str, data: &[u8], channels: usize, block_align: usize, extra: &[u8]) -> Vec<f32> {
    let channels = channels.max(1);
    let block = if block_align > 0 { block_align } else { data.len().max(1) };
    let coefs = ms_coefficients(extra);
    let mut out = Vec::new();
    for chunk in data.chunks(block) {
        let pcm = match codec {
            "adpcm_ima_wav" => ima_block(chunk, channels),
            "adpcm_ms" => ms_block(chunk, channels, &coefs),
            _ => Vec::new(),
        };
        out.extend(pcm.into_iter().map(|s| f32::from(s) / 32768.0));
    }
    out
}

fn clip16(v: i32) -> i16 {
    v.clamp(-32768, 32767) as i16
}

fn ima_nibble(predictor: &mut i32, index: &mut i32, nibble: u8) -> i16 {
    let step = IMA_STEPS[*index as usize];
    let delta = i32::from(nibble & 7);
    let diff = ((2 * delta + 1) * step) >> 3;
    *predictor = if nibble & 8 != 0 { *predictor - diff } else { *predictor + diff };
    *predictor = i32::from(clip16(*predictor));
    *index = (*index + IMA_INDEX[delta as usize]).clamp(0, 88);
    *predictor as i16
}

fn ima_block(block: &[u8], ch: usize) -> Vec<i16> {
    if block.len() < 4 * ch {
        return Vec::new();
    }
    let mut predictor = Vec::with_capacity(ch);
    let mut index = Vec::with_capacity(ch);
    for c in 0..ch {
        predictor.push(i32::from(i16::from_le_bytes([block[4 * c], block[4 * c + 1]])));
        index.push(i32::from(block[4 * c + 2]).min(88));
    }
    let mut per_channel: Vec<Vec<i16>> = predictor.iter().map(|&p| vec![p as i16]).collect();
    // Groups of 4 bytes per channel, channel after channel; each byte holds two samples, low nibble first.
    for group in block[4 * ch..].chunks(4 * ch) {
        for c in 0..ch {
            let Some(bytes) = group.get(4 * c..(4 * c + 4).min(group.len())) else { break };
            for &b in bytes {
                for nibble in [b & 0x0F, b >> 4] {
                    let s = ima_nibble(&mut predictor[c], &mut index[c], nibble);
                    per_channel[c].push(s);
                }
            }
        }
    }
    interleave(&per_channel)
}

fn interleave(per_channel: &[Vec<i16>]) -> Vec<i16> {
    let frames = per_channel.iter().map(Vec::len).min().unwrap_or(0);
    let mut out = Vec::with_capacity(frames * per_channel.len());
    for i in 0..frames {
        for ch in per_channel {
            out.push(ch[i]);
        }
    }
    out
}

/// The predictor coefficient pairs of the file, or the standard seven.
fn ms_coefficients(extra: &[u8]) -> Vec<(i32, i32)> {
    let standard = || MS_COEF1.iter().copied().zip(MS_COEF2.iter().copied()).collect::<Vec<_>>();
    if extra.len() < 4 {
        return standard();
    }
    let n = usize::from(u16::from_le_bytes([extra[2], extra[3]]));
    if n == 0 || n > 256 || extra.len() < 4 + 4 * n {
        return standard();
    }
    (0..n)
        .map(|i| {
            let at = 4 + 4 * i;
            (i32::from(i16::from_le_bytes([extra[at], extra[at + 1]])), i32::from(i16::from_le_bytes([extra[at + 2], extra[at + 3]])))
        })
        .collect()
}

struct MsChannel {
    coef: (i32, i32),
    delta: i32,
    sample1: i32,
    sample2: i32,
}

impl MsChannel {
    fn nibble(&mut self, nibble: u8) -> i16 {
        // The coefficients are in units of 1/256 (the file's table, or the standard one). C integer division:
        // truncation toward zero, which is what Rust's `/` does as well. Evaluate in i64 so extreme
        // (-32768 * -32768) + (-32768 * -32768) coefficients cannot overflow i32.
        let predicted =
            ((i64::from(self.sample1) * i64::from(self.coef.0) + i64::from(self.sample2) * i64::from(self.coef.1)) / 256).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let signed = if nibble & 8 != 0 { i32::from(nibble) - 16 } else { i32::from(nibble) };
        let value = i32::from(clip16(predicted.saturating_add(signed.saturating_mul(self.delta))));
        self.sample2 = self.sample1;
        self.sample1 = value;
        self.delta = ((MS_ADAPT[usize::from(nibble)] * self.delta) >> 8).clamp(16, i32::MAX / 768);
        value as i16
    }
}

fn ms_block(block: &[u8], ch: usize, coefs: &[(i32, i32)]) -> Vec<i16> {
    let header = 7 * ch;
    if block.len() < header || ch > 2 {
        return Vec::new();
    }
    let word = |at: usize| i32::from(i16::from_le_bytes([block[at], block[at + 1]]));
    let mut state: Vec<MsChannel> = (0..ch)
        .map(|c| {
            let predictor = usize::from(block[c]).min(coefs.len() - 1);
            MsChannel { coef: coefs[predictor], delta: word(ch + 2 * c), sample1: word(3 * ch + 2 * c), sample2: word(5 * ch + 2 * c) }
        })
        .collect();
    let mut per_channel: Vec<Vec<i16>> = state.iter().map(|s| vec![s.sample2 as i16, s.sample1 as i16]).collect();
    for &b in &block[header..] {
        let (high, low) = (b >> 4, b & 0x0F);
        if ch == 1 {
            let (a, c) = (state[0].nibble(high), state[0].nibble(low));
            per_channel[0].extend([a, c]);
        } else {
            let (a, c) = (state[0].nibble(high), state[1].nibble(low));
            per_channel[0].push(a);
            per_channel[1].push(c);
        }
    }
    interleave(&per_channel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_sizes_give_the_standard_frame_counts() {
        // Mono 256-byte IMA block: 4-byte header + 252 bytes × 2 samples + the header sample = 505.
        assert_eq!(samples_per_block("adpcm_ima_wav", 256, 1), Some(505));
        // Stereo 2048-byte IMA block: 1 + (2048 − 8) / 8 × 8 = 2041.
        assert_eq!(samples_per_block("adpcm_ima_wav", 2048, 2), Some(2041));
        // Microsoft mono 256: 2 + 249 × 2 = 500; stereo 512: 2 + (512 − 14) = 500.
        assert_eq!(samples_per_block("adpcm_ms", 256, 1), Some(500));
        assert_eq!(samples_per_block("adpcm_ms", 512, 2), Some(500));
        assert_eq!(samples_per_block("adpcm_ms", 6, 1), None);
        assert_eq!(samples_per_block("mp3", 512, 1), None);
    }

    /// Reference encoder for IMA: the inverse of the decoder, to check that a signal survives.
    fn ima_encode_block(samples: &[Vec<i16>]) -> Vec<u8> {
        let ch = samples.len();
        let mut out = Vec::new();
        let mut state: Vec<(i32, i32)> = samples.iter().map(|s| (i32::from(s[0]), 0)).collect();
        for (c, s) in samples.iter().enumerate() {
            out.extend(s[0].to_le_bytes());
            out.extend([0, 0]);
            state[c] = (i32::from(s[0]), 0);
        }
        let frames = samples[0].len();
        let mut codes: Vec<Vec<u8>> = vec![Vec::new(); ch];
        for c in 0..ch {
            let (mut pred, mut idx) = state[c];
            for &target in &samples[c][1..] {
                let step = IMA_STEPS[idx as usize];
                let diff = i32::from(target) - pred;
                let mut nib = if diff < 0 { 8u8 } else { 0 };
                let mag = diff.abs();
                let delta = ((mag * 4 / step.max(1)).min(7)) as u8;
                nib |= delta;
                let _ = ima_nibble(&mut pred, &mut idx, nib);
                codes[c].push(nib);
            }
        }
        assert_eq!((frames - 1) % 8, 0);
        for g in 0..(frames - 1) / 8 {
            for chan in codes.iter().take(ch) {
                for k in 0..4 {
                    out.push(chan[g * 8 + 2 * k] | (chan[g * 8 + 2 * k + 1] << 4));
                }
            }
        }
        out
    }

    #[test]
    fn ima_stereo_round_trip_follows_the_signal_with_channels_in_the_right_order() {
        let n = 1 + 8 * 60;
        let left: Vec<i16> = (0..n).map(|i| (8000.0 * (i as f32 * 0.05).sin()) as i16).collect();
        let right: Vec<i16> = (0..n).map(|i| (-6000.0 * (i as f32 * 0.03).cos()) as i16).collect();
        let block = ima_encode_block(&[left.clone(), right.clone()]);
        assert_eq!(samples_per_block("adpcm_ima_wav", block.len(), 2), Some(n));
        let pcm = decode("adpcm_ima_wav", &block, 2, block.len(), &[]);
        assert_eq!(pcm.len(), 2 * n);
        // The first frame is the header samples, exactly.
        assert_eq!((pcm[0] * 32768.0) as i32, i32::from(left[0]));
        assert_eq!((pcm[1] * 32768.0) as i32, i32::from(right[0]));
        let err = |chan: usize, src: &[i16]| src.iter().enumerate().map(|(i, &s)| (pcm[2 * i + chan] * 32768.0 - f32::from(s)).abs()).fold(0.0f32, f32::max);
        // Quantisation noise of a 4-bit coder on a smooth signal; swapped channels would be off by thousands.
        assert!(err(0, &left) < 1500.0 && err(1, &right) < 1500.0, "{} {}", err(0, &left), err(1, &right));
    }

    #[test]
    fn several_blocks_in_one_packet_are_decoded_one_by_one() {
        let n = 1 + 8 * 8;
        let a: Vec<i16> = (0..n).map(|i| (3000.0 * (i as f32 * 0.1).sin()) as i16).collect();
        let b: Vec<i16> = a.iter().map(|&v| v / 2 + 500).collect();
        let (ba, bb) = (ima_encode_block(std::slice::from_ref(&a)), ima_encode_block(std::slice::from_ref(&b)));
        let mut both = ba.clone();
        both.extend(&bb);
        let joint = decode("adpcm_ima_wav", &both, 1, ba.len(), &[]);
        let mut apart = decode("adpcm_ima_wav", &ba, 1, ba.len(), &[]);
        apart.extend(decode("adpcm_ima_wav", &bb, 1, bb.len(), &[]));
        assert_eq!(joint, apart);
        assert_eq!(joint.len(), 2 * n, "each block restarts from its own header");
    }

    #[test]
    fn microsoft_adpcm_follows_the_specified_arithmetic() {
        // Mono, predictor 0 (coefficients 256/0), delta 16, sample1 100, sample2 90.
        let mut block = vec![0u8];
        block.extend(16i16.to_le_bytes());
        block.extend(100i16.to_le_bytes());
        block.extend(90i16.to_le_bytes());
        // Nibbles 2 then 0xF (−1).
        block.push(0x2F);
        let pcm: Vec<i32> = decode("adpcm_ms", &block, 1, block.len(), &[]).iter().map(|s| (s * 32768.0).round() as i32).collect();
        // Header: sample2 then sample1. First nibble: (100·256 + 90·0)/256 = 100, + 2·16 = 132; delta = 230·16>>8 = 14 → 16.
        // Second nibble −1: (132·256)/256 = 132 − 16 = 116.
        assert_eq!(pcm, vec![90, 100, 132, 116]);
    }

    #[test]
    fn microsoft_stereo_alternates_channels_in_each_byte() {
        let mut block = vec![0u8, 0];
        for d in [16i16, 16, 1000, -1000, 900, -900] {
            block.extend(d.to_le_bytes());
        }
        block.push(0x00);
        let pcm = decode("adpcm_ms", &block, 2, block.len(), &[]);
        // Frames: (sample2, sample2'), (sample1, sample1'), then one frame from the byte.
        assert_eq!(pcm.len(), 6);
        assert!((pcm[0] * 32768.0 - 900.0).abs() < 0.5 && (pcm[1] * 32768.0 + 900.0).abs() < 0.5);
        assert!((pcm[2] * 32768.0 - 1000.0).abs() < 0.5 && (pcm[3] * 32768.0 + 1000.0).abs() < 0.5);
    }

    #[test]
    fn truncated_or_unusable_blocks_do_not_panic() {
        assert!(decode("adpcm_ima_wav", &[1, 2], 2, 8, &[]).is_empty());
        assert!(decode("adpcm_ms", &[0, 1, 2, 3], 1, 8, &[]).is_empty());
        // Coefficient table cut short: the standard one is used.
        assert_eq!(ms_coefficients(&[0, 0, 7, 0, 1]).len(), 7);
        // A hostile index byte is clamped.
        let mut block = vec![250u8];
        block.extend([16, 0, 0, 0, 0, 0, 0x11]);
        assert_eq!(decode("adpcm_ms", &block, 1, block.len(), &[]).len(), 4);
        // Extreme (-32768) MS-ADPCM coefficients + samples must not overflow i32.
        let mut extra = vec![0, 0, 1, 0];
        extra.extend_from_slice(&i16::MIN.to_le_bytes());
        extra.extend_from_slice(&i16::MIN.to_le_bytes());
        let mut extreme = vec![0u8];
        extreme.extend_from_slice(&16i16.to_le_bytes());
        extreme.extend_from_slice(&i16::MIN.to_le_bytes());
        extreme.extend_from_slice(&i16::MIN.to_le_bytes());
        extreme.push(0x00);
        assert_eq!(decode("adpcm_ms", &extreme, 1, extreme.len(), &extra).len(), 4);
    }
}
