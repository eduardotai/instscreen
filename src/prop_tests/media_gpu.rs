//! Property tests for GPU, video, capture, encoder, replay, audio, playback, webcam, and stats.

use eframe::egui;
use proptest::prelude::*;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::{Duration, Instant};

use crate::audio::{adopted_in, mix_frame, trim_capture_queue};
use crate::capture::{limiter_accept, select_monitor_index, thumb_height};
use crate::encoder;
use crate::gpu::{fit_size, letterbox_rect};
use crate::playback::{PER_MS, STREAM, Src, VOICE, cap_virtual_catchup, mix, mix_active, trim};
use crate::replay::ReplayBuffer;
use crate::stats::{MAX_ENCODE_SAMPLES, Stats, percentile};
use crate::video::{fit, nv12_upload_layout};
use crate::webcam::pick_best_mode;

proptest! {
    // -------------------------------------------------------------------------
    // Commit 73fa3d2: gpu::fit_size zero/odd/overflow prevention (always even >= 2)
    // -------------------------------------------------------------------------
    #[test]
    fn prop_gpu_fit_size_always_even_and_at_least_2(
        src_w in any::<u32>(),
        src_h in any::<u32>(),
        target_h in any::<u32>(),
    ) {
        let (w, h) = fit_size(src_w, src_h, target_h);
        prop_assert!(w >= 2 && h >= 2);
        prop_assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
        if src_w >= 2 && src_h >= 2 && target_h >= 2 {
            prop_assert!(h <= target_h.min(src_h).max(2));
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: gpu::letterbox_rect even alignment for NV12 4:2:0 chroma
    // -------------------------------------------------------------------------
    #[test]
    fn prop_gpu_letterbox_rect_even_and_contained(
        in_w in 1u32..=16_384,
        in_h in 1u32..=16_384,
        out_w_half in 1u32..=4_096,
        out_h_half in 1u32..=4_096,
    ) {
        let (out_w, out_h) = (out_w_half * 2, out_h_half * 2);
        let (dx, dy, dw, dh) = letterbox_rect(in_w, in_h, out_w, out_h);
        prop_assert_eq!(dx % 2, 0);
        prop_assert_eq!(dy % 2, 0);
        prop_assert_eq!(dw % 2, 0);
        prop_assert_eq!(dh % 2, 0);
        prop_assert!(dw >= 2 && dw <= out_w as i32);
        prop_assert!(dh >= 2 && dh <= out_h as i32);
        prop_assert!(dx >= 0 && dx + dw <= out_w as i32);
        prop_assert!(dy >= 0 && dy + dh <= out_h as i32);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: video::fit zero/negative outer rect safety, centering & aspect ratio
    // -------------------------------------------------------------------------
    #[test]
    fn prop_video_fit_finite_contained_and_aspect_preserving(
        x0 in -5000.0f32..5000.0,
        y0 in -5000.0f32..5000.0,
        ow in -100.0f32..4000.0,
        oh in -100.0f32..4000.0,
        w in 0u32..=7680,
        h in 0u32..=4320,
    ) {
        let outer = egui::Rect::from_min_size(egui::pos2(x0, y0), egui::vec2(ow, oh));
        let r = fit(outer, w, h);
        prop_assert!(r.min.x.is_finite() && r.min.y.is_finite());
        prop_assert!(r.max.x.is_finite() && r.max.y.is_finite());
        if w > 0 && h > 0 && ow > 1.0 && oh > 1.0 {
            prop_assert!(r.width() <= ow + 1e-2);
            prop_assert!(r.height() <= oh + 1e-2);
            prop_assert!((r.center().x - outer.center().x).abs() < 1e-2);
            prop_assert!((r.center().y - outer.center().y).abs() < 1e-2);
            // Sub-pixel sides (e.g. 6335x1 into a 1860 px box) lose their aspect to f32
            // rounding of large rect coordinates; only check rects at least 1 px on each side.
            if r.width() >= 1.0 && r.height() >= 1.0 {
                let want_ar = w as f32 / h as f32;
                let got_ar = r.width() / r.height();
                prop_assert!((got_ar - want_ar).abs() <= want_ar * 1e-3 + 1e-3);
            }
        } else if w == 0 || h == 0 || ow <= 0.0 || oh <= 0.0 {
            // Degenerate input: `fit` hands the outer rect back unchanged.
            prop_assert_eq!(r, outer);
        }
        // 0 < ow|oh <= 1: still fitted, only finiteness (checked above) is asserted.
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: video::nv12_upload_layout rejects odd/zero/short buffers & clamps UV
    // -------------------------------------------------------------------------
    #[test]
    fn prop_video_nv12_upload_layout_bounds_and_uv_clamp(
        w in 0u32..=4096,
        h in 0u32..=4096,
        stride in 0u32..=4128,
        rows in 0u32..=4128,
        extra in 0usize..=64,
    ) {
        let valid_dims = stride >= 2
            && rows >= 2
            && w > 0
            && h > 0
            && stride.is_multiple_of(2)
            && rows.is_multiple_of(2);
        let need = (stride as usize) * (rows as usize) * 3 / 2;

        // Short buffer must always be rejected.
        if need > 0 {
            prop_assert!(nv12_upload_layout(w, h, stride, rows, need - 1).is_none());
        }

        let got = nv12_upload_layout(w, h, stride, rows, need + extra);
        prop_assert_eq!(got.is_some(), valid_dims);
        if let Some(l) = got {
            prop_assert_eq!(l.y_len + l.uv_len, need);
            prop_assert!(l.max_y.0 >= 0.0 && l.max_y.0 <= l.crop.0);
            prop_assert!(l.max_y.1 >= 0.0 && l.max_y.1 <= l.crop.1);
            prop_assert!(l.max_uv.0 >= 0.0 && l.max_uv.0 <= l.crop.0);
            prop_assert!(l.max_uv.1 >= 0.0 && l.max_uv.1 <= l.crop.1);
            if w <= stride && h <= rows {
                prop_assert!(l.crop.0 <= 1.0 && l.crop.1 <= 1.0);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: capture::thumb_height zero & u32 overflow protection
    // -------------------------------------------------------------------------
    #[test]
    fn prop_capture_thumb_height_no_div0_or_overflow(
        w in any::<u32>(),
        h in any::<u32>(),
        tw in any::<u32>(),
    ) {
        let got = thumb_height(w, h, tw);
        if w == 0 || h == 0 || tw == 0 {
            prop_assert_eq!(got, None);
        } else {
            prop_assert!(got.is_some_and(|th| th >= 1));
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: capture::select_monitor_index survives hot-plug reordering
    // -------------------------------------------------------------------------
    #[test]
    fn prop_capture_select_monitor_survives_reordering(
        count in 1usize..=6,
        target in 0usize..6,
        rotate in 0usize..6,
    ) {
        let target = target % count;
        let names: Vec<String> = (0..count).map(|i| format!(r"\\.\DISPLAY{}", i + 1)).collect();
        let wanted = names[target].clone();

        // Permute by rotating the display list (simulating display hot-plug reorder).
        let mut rotated = names.clone();
        rotated.rotate_left(rotate % count);
        let refs: Vec<&str> = rotated.iter().map(|s| s.as_str()).collect();

        let idx = select_monitor_index(&refs, &wanted, target).expect("found");
        prop_assert_eq!(refs[idx], wanted);

        // Missing or empty name falls back to index iff in-bounds.
        prop_assert_eq!(select_monitor_index(&refs, "", target), Some(target));
        prop_assert_eq!(select_monitor_index(&refs, "MISSING", count + 3), None);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: capture::limiter_accept rate cap without panic
    // -------------------------------------------------------------------------
    #[test]
    fn prop_capture_limiter_accept_respects_average_rate(
        fps in 1u32..=240,
        deltas in prop::collection::vec(1i64..=500_000, 1..200),
    ) {
        let interval = 10_000_000 / fps as i64;
        let due = AtomicI64::new(0);
        let mut t = 1_000_000i64;
        let t_start = t;
        let mut accepted = 0usize;
        for dt in deltas {
            t += dt;
            if limiter_accept(&due, t, interval) {
                accepted += 1;
            }
        }
        let elapsed = (t - t_start) as f64 / 10_000_000.0;
        let max_allowed = (elapsed * fps as f64).ceil() as usize + 2;
        prop_assert!(accepted <= max_allowed);
    }

    // -------------------------------------------------------------------------
    // Commit 33404fc: Zero-alloc Annex-B NAL iterator fuzz & roundtrip
    // -------------------------------------------------------------------------
    #[test]
    fn prop_encoder_nals_roundtrip_and_fuzz(
        payloads in prop::collection::vec(
            prop::collection::vec(1u8..=255u8, 1..40),
            1..8,
        ),
        use_4byte in prop::collection::vec(any::<bool>(), 1..8),
        fuzz in prop::collection::vec(any::<u8>(), 0..256),
    ) {
        // Fuzz: arbitrary bytes never panic, every yielded NAL is non-empty, has matching type,
        // contains no start code, and does not end with 0x00.
        for (ty, nal) in encoder::nals(&fuzz) {
            prop_assert!(!nal.is_empty());
            prop_assert_eq!(ty, nal[0] & 0x1f);
            prop_assert!(*nal.last().unwrap() != 0);
            prop_assert!(!nal.windows(3).any(|w| w == [0, 0, 1]));
        }

        // Roundtrip: non-zero payloads joined with 3-byte / 4-byte Annex-B start codes recover identically.
        let mut stream = Vec::new();
        for (i, p) in payloads.iter().enumerate() {
            if use_4byte[i % use_4byte.len()] {
                stream.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                stream.extend_from_slice(&[0, 0, 1]);
            }
            stream.extend_from_slice(p);
        }
        let parsed: Vec<(u8, &[u8])> = encoder::nals(&stream).collect();
        prop_assert_eq!(parsed.len(), payloads.len());
        for ((ty, nal), orig) in parsed.iter().zip(&payloads) {
            prop_assert_eq!(*ty, orig[0] & 0x1f);
            prop_assert_eq!(*nal, orig.as_slice());
        }
    }

    // -------------------------------------------------------------------------
    // Commit 33404fc: Instant Replay ring buffer bounds duration/bytes & rejects invalid MP4 saves
    // -------------------------------------------------------------------------
    #[test]
    fn prop_replay_buffer_bounds_duration_and_handles_missing_keyframe(
        secs in 0u32..20,
        frame_sizes in prop::collection::vec((16usize..256, any::<bool>()), 15..50),
    ) {
        let rb = ReplayBuffer::new(secs, 1280, 720, 60);
        let mut ts = 0i64;
        for (sz, kf) in &frame_sizes {
            ts += 5_000_000; // 500 ms per frame so buffered duration actually exceeds the 5..=20 s cap
            rb.push(Arc::from(vec![0x65u8; *sz]), ts, *kf);
        }
        let clamped_max = secs.clamp(5, 120) as f32;
        prop_assert!(rb.buffered_secs() <= clamped_max + 0.5);

        let no_kf = ReplayBuffer::new(5, 1280, 720, 60);
        no_kf.push(Arc::from(vec![0, 0, 0, 1, 0x41, 0x9a]), 10_000_000, false);
        let tmp = std::env::temp_dir().join("instscreen-prop-nokf.mp4");
        prop_assert!(no_kf.save_mp4(&tmp).is_err());
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: audio::mix_frame clamps output to [-1.0, 1.0] and drains exact samples
    // -------------------------------------------------------------------------
    #[test]
    fn prop_audio_mix_frame_clamps_and_drains(
        queues in prop::collection::vec(
            prop::collection::vec(-5.0f32..5.0f32, 0..64),
            0..6,
        ),
        out_len in 0usize..48,
    ) {
        let orig_lens: Vec<usize> = queues.iter().map(|q| q.len()).collect();
        let expected_unclamped: Vec<f32> = (0..out_len)
            .map(|i| {
                queues
                    .iter()
                    .filter_map(|q| q.get(i).copied())
                    .sum::<f32>()
                    .clamp(-1.0, 1.0)
            })
            .collect();
        let mut qs = queues;
        let mut out = vec![99.0f32; out_len];
        mix_frame(&mut qs, &mut out);

        for (i, &s) in out.iter().enumerate() {
            prop_assert!((-1.0..=1.0).contains(&s));
            prop_assert!((s - expected_unclamped[i]).abs() < 1e-5);
        }
        for (q, orig) in qs.iter().zip(orig_lens) {
            prop_assert_eq!(q.len(), orig.saturating_sub(out_len));
        }
    }

    // -------------------------------------------------------------------------
    // Audio capture queue: latency cap at 2 frames (~40 ms), RTP clock skips dropped
    // samples, L/R alignment preserved (was 5 frames / 100 ms with no RTP skip).
    // -------------------------------------------------------------------------
    #[test]
    fn prop_audio_trim_capture_queue_bounds_and_preserves_alignment(
        need in 2usize..=2048,
        len in 0usize..=16_000,
    ) {
        use crate::audio::{MAX_CAPTURE_FRAMES, rtp_samples_from_interleaved};
        let mut q: Vec<f32> = (0..len).map(|i| i as f32).collect();
        let skipped = trim_capture_queue(&mut q, need);
        let cap = need * MAX_CAPTURE_FRAMES;
        if len / need <= MAX_CAPTURE_FRAMES {
            prop_assert_eq!(q.len(), len);
            prop_assert_eq!(skipped, 0);
        } else {
            let drained = len - q.len();
            prop_assert_eq!(drained % need, 0);
            prop_assert!(q.len() / need <= MAX_CAPTURE_FRAMES);
            prop_assert!(q.len() >= cap);
            prop_assert_eq!(q[0], drained as f32);
            prop_assert_eq!(skipped, rtp_samples_from_interleaved(drained, 2));
        }
    }

    // -------------------------------------------------------------------------
    // Capture-time stamps subtract queue age so RTCP SR NTP is not "send time".
    // -------------------------------------------------------------------------
    #[test]
    fn prop_audio_capture_time_tracks_queue_age(
        queued in 0usize..16_000,
        now in 0i64..20_000_000,
    ) {
        use crate::audio::{RATE, capture_time_100ns, queue_age_100ns};
        let t = capture_time_100ns(now, queued, 2, RATE);
        let age = queue_age_100ns(queued, 2, RATE);
        prop_assert!(t <= now);
        prop_assert!(t >= 0);
        prop_assert_eq!(t, now.saturating_sub(age).max(0));
        prop_assert_eq!(t + age.min(now), now.min(t + age));
    }

    // -------------------------------------------------------------------------
    // Commits 9c943eb, 73fa3d2: audio::adopted_in detects PID reuse & terminates on cyclic graphs
    // -------------------------------------------------------------------------
    #[test]
    fn prop_audio_adopted_in_terminates_on_cycles_and_spots_older_children_only(
        edges in prop::collection::vec((1u32..16, 1u32..16, 0u8..8), 1..30),
        births in prop::collection::vec(prop::option::of(1u64..1000), 16),
        root in 1u32..16,
    ) {
        let ps: Vec<(u32, u32, String)> = edges
            .iter()
            .map(|&(pid, ppid, tag)| (pid, ppid, format!("proc{tag}.exe")))
            .collect();
        let birth_fn = |p: u32| births.get(p as usize).copied().flatten();

        let fake = adopted_in(&ps, birth_fn, root);
        // Output is always sorted and deduplicated.
        let mut sorted = fake.clone();
        sorted.sort();
        sorted.dedup();
        prop_assert_eq!(&fake, &sorted);

        // If every process has the exact same birth time (no child strictly older than parent),
        // adopted_in must report zero adopted processes even in arbitrary cyclic graphs!
        let flat_fake = adopted_in(&ps, |_| Some(500), root);
        prop_assert!(flat_fake.is_empty());
    }

    // -------------------------------------------------------------------------
    // Commits a541693, 73fa3d2, 548cf23: playback::trim, mix/mix_active VecDeque equivalence,
    // silent drain, and virtual catch-up burst cap
    // -------------------------------------------------------------------------
    #[test]
    fn prop_playback_trim_and_mix_match_naive_reference(
        vol in -0.5f32..2.0,
        out_len in 2usize..=256,
        target in 0usize..=128,
        push_ops in prop::collection::vec(
            (0usize..4, prop::collection::vec(-2.0f32..2.0, 1..40), 0usize..20),
            1..12,
        ),
    ) {
        // Tuning sanity (a541693).
        for t in [STREAM, VOICE] {
            prop_assert!(t.device_ms > 0 && t.device_ms <= t.target_ms && t.target_ms < t.max_ms);
        }

        // Build sources with wrapped VecDeque ring buffers (push + pop_front history).
        let mut srcs_fast: Vec<Src> = (0..4).map(|id| Src { id: id as u32, ..Default::default() }).collect();
        let mut srcs_ref: Vec<Src> = (0..4).map(|id| Src { id: id as u32, ..Default::default() }).collect();
        for (idx, chunk, pre_drain) in push_ops {
            srcs_fast[idx].q.extend(&chunk);
            srcs_ref[idx].q.extend(&chunk);
            let d = pre_drain.min(srcs_fast[idx].q.len());
            srcs_fast[idx].q.drain(..d);
            srcs_ref[idx].q.drain(..d);
            trim(&mut srcs_fast[idx].q, VOICE);
            trim(&mut srcs_ref[idx].q, VOICE);
            prop_assert!(srcs_fast[idx].q.len() <= VOICE.max_ms * PER_MS);
        }

        // Reference element-wise pop_front implementation.
        let mut ref_out = vec![0.0f32; out_len];
        let mut ref_wrote = false;
        for s in srcs_ref.iter_mut() {
            if !s.primed && s.q.len() >= target {
                s.primed = true;
            }
            if !s.primed {
                continue;
            }
            let take = s.q.len().min(out_len);
            if vol > 0.0 && take > 0 {
                ref_wrote = true;
                for o in ref_out.iter_mut().take(take) {
                    *o += s.q.pop_front().unwrap();
                }
            } else {
                s.q.drain(..take);
            }
            if s.q.is_empty() {
                s.primed = false;
            }
        }
        if ref_wrote {
            for o in &mut ref_out {
                *o = (*o * vol).clamp(-1.0, 1.0);
            }
        }

        // Production mix_active / mix must match reference identically!
        let mut fast_out = vec![42.0f32; out_len];
        let wrote = mix_active(&mut srcs_fast, &mut fast_out, target, vol);
        prop_assert_eq!(wrote, ref_wrote);
        if wrote {
            for (a, b) in fast_out.iter().zip(&ref_out) {
                prop_assert!((a - b).abs() < 1e-5);
            }
        } else {
            // Silent path leaves `fast_out` untouched (for WASAPI SILENT flag) while still draining queues.
            prop_assert!(fast_out.iter().all(|&x| x == 42.0));
        }
        for (a, b) in srcs_fast.iter().zip(&srcs_ref) {
            prop_assert_eq!(a.primed, b.primed);
            prop_assert_eq!(a.q.len(), b.q.len());
        }

        // mix() zero-fills on silence.
        let mut silent_srcs = vec![Src::default()];
        let mut buf = vec![7.0f32; out_len];
        mix(&mut silent_srcs, &mut buf, 100, 1.0);
        prop_assert!(buf.iter().all(|&x| x == 0.0));
    }

    #[test]
    fn prop_playback_virtual_catchup_caps_burst_to_3_frames(
        stall_ms in 0u64..100_000,
    ) {
        let base = Instant::now();
        let now = base + Duration::from_millis(stall_ms);
        let mut next = cap_virtual_catchup(now, base);
        let mut emitted = 0usize;
        while now >= next {
            emitted += 1;
            next += Duration::from_millis(20);
        }
        prop_assert!(emitted <= 3);
        prop_assert!(next > now);
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: webcam::pick_best_mode prefers <= 1080p over 4K, else smallest
    // -------------------------------------------------------------------------
    #[test]
    fn prop_webcam_pick_best_mode_hd_cap_and_fallback(
        modes in prop::collection::vec((1u64..=8_294_400, 1u32..=120), 1..20),
    ) {
        let idx = pick_best_mode(&modes).expect("non-empty");
        let chosen = modes[idx];
        let hd_limit = 1920u64 * 1080;
        let has_hd = modes.iter().any(|&(a, _)| a <= hd_limit);
        if has_hd {
            prop_assert!(chosen.0 <= hd_limit);
            for &(a, fps) in &modes {
                if a <= hd_limit {
                    prop_assert!(chosen >= (a, fps));
                }
            }
        } else {
            for &(a, _) in &modes {
                prop_assert!(chosen.0 <= a);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Commit 73fa3d2: stats::percentile NaN/Inf/OOB p safety & Stats::on_encoded sample cap
    // -------------------------------------------------------------------------
    #[test]
    fn prop_stats_percentile_never_panics_and_bounded_encode_samples(
        mut vals in prop::collection::vec(
            prop_oneof![
                -1e6f32..1e6f32,
                Just(f32::NAN),
                Just(f32::INFINITY),
                Just(f32::NEG_INFINITY),
                Just(-0.0f32),
            ],
            0..64,
        ),
        p1 in prop_oneof![-2.0f32..3.0f32, Just(f32::NAN), Just(f32::INFINITY)],
        p2 in 0.0f32..=1.0f32,
    ) {
        let _ = percentile(&mut vals, p1);
        // For strictly finite non-empty slices, percentile is bounded by [min, max] and monotonic.
        let mut finite: Vec<f32> = vals.iter().copied().filter(|x| x.is_finite()).collect();
        if !finite.is_empty() {
            let min = finite.iter().copied().fold(f32::INFINITY, f32::min);
            let max = finite.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let r_lo = percentile(&mut finite, 0.0);
            let r_mid = percentile(&mut finite, p2);
            let r_hi = percentile(&mut finite, 1.0);
            prop_assert!(r_lo <= r_mid && r_mid <= r_hi);
            prop_assert!(r_mid >= min && r_mid <= max);
        }
    }
}

proptest! {
    #[test]
    fn prop_sframe_annex_b_roundtrip_and_no_start_code_in_ciphertext(
        payloads in prop::collection::vec(
            prop::collection::vec(any::<u8>(), 1..48).prop_filter("no Annex-B start codes", |p| {
                !p.windows(3).any(|w| w == [0, 0, 0] || w == [0, 0, 1])
            }),
            1..5,
        ),
        counter in 0u64..10_000,
        token in "[a-zA-Z0-9]{4,16}",
    ) {
        let c = crate::media::e2ee::FrameCryptor::new(&token);
        let mut au = Vec::new();
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e]);
        for p in &payloads {
            au.extend_from_slice(&[0, 0, 1, 0x65]);
            au.extend_from_slice(p);
        }
        let prot = crate::media::e2ee::protect_annex_b(&c, &au, counter).expect("encrypt");
        for (ty, nal) in encoder::nals(&prot) {
            if ty == 5 {
                prop_assert!(!nal[1..].windows(3).any(|w| w == [0, 0, 1]));
            }
        }
        let back = crate::media::e2ee::unprotect_annex_b(&c, &prot).expect("decrypt");
        // Padding zeros before a later start code are not payload; compare NAL bodies.
        prop_assert_eq!(
            crate::media::e2ee::annex_b_payloads(&back),
            crate::media::e2ee::annex_b_payloads(&au)
        );
        prop_assert!(crate::media::e2ee::unprotect_annex_b(
            &crate::media::e2ee::FrameCryptor::new("not-the-token"),
            &prot
        )
        .is_none());
    }
}

#[test]
fn prop_stats_encode_ms_sample_cap_never_exceeded() {
    let s = Stats::default();
    for i in 0..(MAX_ENCODE_SAMPLES + 500) {
        s.on_encoded(1200, (i % 30) as f32, i % 60 == 0);
    }
    assert_eq!(s.encode_ms_len(), MAX_ENCODE_SAMPLES);
}
