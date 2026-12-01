//! `sample.obu`: five 64×48 4:2:0 frames made by libaom (`-g 3`, two key frames), as a low-overhead OBU
//! stream; `sample.yuv`: what FFmpeg decodes from it.

use media_player_400_av1::{Decoder, Layout};

const STREAM: &[u8] = include_bytes!("sample.obu");
const EXPECTED: &[u8] = include_bytes!("sample.yuv");

fn flat(p: &media_player_400_av1::Picture) -> Vec<u8> {
    p.planes.iter().flatten().copied().collect()
}

#[test]
fn a_stream_is_decoded_bit_for_bit_like_ffmpeg() {
    let mut dec = Decoder::new(1).unwrap();
    dec.send(STREAM, Some(7)).unwrap();
    dec.finish();
    let mut all = Vec::new();
    let mut n = 0;
    while let Some(p) = dec.receive() {
        assert_eq!((p.width, p.height, p.bit_depth, p.layout), (64, 48, 8, Layout::I420));
        assert_eq!(p.planes[1].len(), 32 * 24);
        all.extend(flat(&p));
        n += 1;
    }
    assert_eq!(n, 5);
    assert!(all == EXPECTED, "the pictures differ from the reference decoder's");
}

#[test]
fn threads_do_not_change_the_pictures_and_a_flush_starts_over() {
    let mut dec = Decoder::new(4).unwrap();
    dec.send(STREAM, Some(1)).unwrap();
    dec.finish();
    let first: Vec<u8> = std::iter::from_fn(|| dec.receive()).flat_map(|p| flat(&p)).collect();
    assert!(first == EXPECTED);
    dec.flush();
    assert!(dec.receive().is_none());
    dec.send(STREAM, Some(2)).unwrap();
    dec.finish();
    let again: Vec<u8> = std::iter::from_fn(|| dec.receive()).flat_map(|p| flat(&p)).collect();
    assert!(again == EXPECTED, "a decoder restarted after a flush must give the same pictures");
}

#[test]
fn garbage_is_an_error_not_a_crash() {
    let mut dec = Decoder::new(1).unwrap();
    let junk: Vec<u8> = (0..300u32).map(|i| (i * 37 % 251) as u8).collect();
    let _ = dec.send(&junk, Some(0));
    // Still usable afterwards.
    dec.flush();
    dec.send(STREAM, None).unwrap();
    dec.finish();
    assert_eq!(std::iter::from_fn(|| dec.receive()).count(), 5);
}
