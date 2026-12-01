//! Diagnostic stream dumper: `decode_dump <file> <video|audio> [max_errors]`
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use media_player_400_engine::codecs::{AudioDecoder, VideoDecoder};
use media_player_400_engine::container::{MediaKind, open_container};

fn hex(d: &[u8], n: usize) -> String {
    d.iter().take(n).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let kind = if a[2] == "video" { MediaKind::Video } else { MediaKind::Audio };
    let mut input = open_container(&a[1], Arc::new(AtomicBool::new(false))).expect("open");
    let s = input.streams.iter().find(|s| s.kind == kind && !s.is_cover_art).expect("stream").clone();
    println!(
        "stream #{} codec={} tb={:?} {}x{} sr={} ch={} extra={}B [{}]",
        s.index,
        s.codec,
        s.time_base,
        s.width,
        s.height,
        s.sample_rate,
        s.channels,
        s.extra_data.len(),
        hex(&s.extra_data, 24)
    );
    input.discard_except(&[s.index]);
    let mut vdec = (kind == MediaKind::Video).then(|| VideoDecoder::new(&s).expect("vdec"));
    let mut adec = (kind == MediaKind::Audio).then(|| AudioDecoder::new(&s).expect("adec"));
    let (mut n, mut frames, mut samples, mut errs) = (0usize, 0usize, 0usize, 0usize);
    let mut dump: Option<Vec<u8>> = std::env::var("DUMP_F32").ok().map(|_| Vec::new());
    let max_err: usize = a.get(3).and_then(|v| v.parse().ok()).unwrap_or(5);
    while let Some(p) = input.read_packet() {
        if p.stream() != s.index {
            continue;
        }
        let r = if let Some(d) = vdec.as_mut() {
            let r = d.send_packet(&p);
            while d.receive_frame().is_some() {
                frames += 1;
            }
            r
        } else {
            let d = adec.as_mut().unwrap();
            let r = d.send_packet(&p);
            while let Some(f) = d.receive_frame() {
                if frames < 3 {
                    println!("frame {frames}: pts={:?} frames={}", f.pts, f.frames());
                }
                if let Some(o) = dump.as_mut() {
                    for x in &f.samples {
                        o.extend_from_slice(&x.to_le_bytes());
                    }
                }
                frames += 1;
                samples += f.frames();
            }
            r
        };
        if n < 3 {
            println!("pkt {n}: len={} pts={:?} dts={:?} dur={} key={} [{}]", p.data().len(), p.pts(), p.dts(), p.duration(), p.is_key(), hex(p.data(), 16));
        }
        if let Err(e) = r {
            errs += 1;
            if errs <= max_err {
                println!("ERR pkt {n}: len={} pts={:?} key={} [{}] -> {e}", p.data().len(), p.pts(), p.is_key(), hex(p.data(), 16));
            }
        }
        n += 1;
    }
    if let Some(d) = vdec.as_mut() {
        let _ = d.send_eof();
        while d.receive_frame().is_some() {
            frames += 1;
        }
    }
    if let Some(d) = adec.as_mut() {
        let _ = d.send_eof();
        while let Some(f) = d.receive_frame() {
            frames += 1;
            samples += f.frames();
        }
    }
    if let (Some(o), Ok(path)) = (dump, std::env::var("DUMP_F32")) {
        std::fs::write(path, o).unwrap();
    }
    println!("packets={n} errors={errs} frames={frames} samples/ch={samples}");
}
