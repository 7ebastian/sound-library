//! U3 test scenarios for regions and measurements. Every fixture is a small
//! synthetic signal written by the test.

use sl_dsp::wav::{write_wav, SampleFormat, WavSpec};
use sl_dsp::{
    analyze_buffer, base_windows, decode_file, decode_region, measure, measure_bed_stationarity,
    plan_regions, power_spectrum, region_mono_at_rate, spectrogram_png, waveform_png,
    BedStationarity, ImageOptions, RegionKind, SpikeEvent,
};
use std::f64::consts::PI;
use std::path::Path;

/// Deterministic noise in [-1, 1].
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

fn sine(freq: f64, rate: u32, frames: usize, amp: f64) -> Vec<f32> {
    (0..frames)
        .map(|i| (amp * (2.0 * PI * freq * i as f64 / rate as f64).sin()) as f32)
        .collect()
}

fn stereo(mono: &[f32]) -> Vec<f32> {
    mono.iter().flat_map(|v| [*v, *v]).collect()
}

fn write(path: &Path, rate: u32, channels: u16, format: SampleFormat, samples: &[f32]) {
    write_wav(path, WavSpec { sample_rate: rate, channels, format }, samples, &[]).unwrap();
}

// Scenario 1: an 81 s file yields windows covering its full length with 5 s hops.
#[test]
fn long_file_is_covered_by_windows_on_a_five_second_hop() {
    let rate = 8_000u32;
    let frames = 81 * rate as usize;
    let mut rng = Lcg(7);
    let samples: Vec<f32> = (0..frames).map(|_| rng.next() * 0.2).collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.wav");
    write(&path, rate, 1, SampleFormat::Pcm16, &samples);

    let audio = decode_file(&path).unwrap();
    assert_eq!(audio.frames(), frames as u64);
    let profile = analyze_buffer(&audio.samples, audio.channels, audio.sample_rate);
    let regions = plan_regions(&profile, &[]);
    let windows: Vec<(u64, u64)> = regions
        .iter()
        .filter(|r| r.kind == RegionKind::Window)
        .map(|r| (r.start_frame, r.end_frame))
        .collect();

    let r = rate as u64;
    let mut expected: Vec<(u64, u64)> = (0..=14).map(|i| (i * 5 * r, i * 5 * r + 10 * r)).collect();
    expected.push((71 * r, 81 * r));
    assert_eq!(windows, expected);
    assert_eq!(windows, base_windows(frames as u64, rate));
    // Full coverage with no gap, and every window is exactly 10 s.
    let mut covered = 0u64;
    for (s, e) in &windows {
        assert!(*s <= covered, "gap before {s}");
        assert_eq!(e - s, 10 * r);
        covered = covered.max(*e);
    }
    assert_eq!(covered, frames as u64);
}

// Scenario 2: a 4.9 s file yields one whole-file region.
#[test]
fn short_file_is_one_whole_file_region() {
    let rate = 48_000u32;
    let frames = (4.9 * rate as f64) as usize;
    let mut rng = Lcg(11);
    let samples: Vec<f32> = (0..frames).map(|_| rng.next() * 0.1).collect();
    let profile = analyze_buffer(&samples, 1, rate);
    let regions = plan_regions(&profile, &[]);
    let windows: Vec<_> = regions.iter().filter(|r| r.kind == RegionKind::Window).collect();
    assert_eq!(windows.len(), 1);
    assert_eq!((windows[0].start_frame, windows[0].end_frame), (0, frames as u64));
}

/// Integrated loudness from FFmpeg's own EBU R128 meter.
fn ffmpeg_lufs(path: &Path) -> f64 {
    let out = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args(["-af", "ebur128", "-f", "null", "-"])
        .output()
        .expect("ffmpeg must be installed for the loudness cross-check");
    let text = String::from_utf8_lossy(&out.stderr);
    let summary = text.rsplit("Integrated loudness:").next().expect("ffmpeg summary");
    let line = summary.lines().find(|l| l.trim_start().starts_with("I:")).expect("I: line");
    line.trim()
        .trim_start_matches("I:")
        .trim()
        .trim_end_matches("LUFS")
        .trim()
        .parse()
        .expect("loudness number")
}

// Scenario 3: a 1 kHz tone peaks within one FFT bin and agrees with FFmpeg to
// 0.2 LU. Silence returns no invented level.
#[test]
fn tone_spectrum_and_loudness_match_independent_readings() {
    let rate = 48_000u32;
    let tone = sine(1000.0, rate, 5 * rate as usize, 0.1);
    let (power, bin_hz) = power_spectrum(&tone, rate);
    let (peak_bin, _) = power
        .iter()
        .enumerate()
        .fold((0usize, 0.0f32), |acc, (i, p)| if *p > acc.1 { (i, *p) } else { acc });
    assert!(
        (peak_bin as f64 * bin_hz - 1000.0).abs() <= bin_hz,
        "peak at {} Hz, bin width {bin_hz}",
        peak_bin as f64 * bin_hz
    );

    let samples = stereo(&tone);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tone.wav");
    write(&path, rate, 2, SampleFormat::Pcm24, &samples);
    let audio = decode_file(&path).unwrap();
    let m = measure(&audio.samples, audio.channels, audio.sample_rate);
    let ours = m.lufs_i.expect("a 5 s tone has integrated loudness");
    let theirs = ffmpeg_lufs(&path);
    assert!((ours - theirs).abs() <= 0.2, "ours {ours} LUFS, ffmpeg {theirs} LUFS");

    // Plain level facts for the same tone: -20 dBFS peak, -23 dBFS RMS.
    assert!((m.sample_peak_db.unwrap() + 20.0).abs() < 0.05);
    assert!((m.rms_db.unwrap() + 23.01).abs() < 0.05);
    assert!((m.centroid_hz.unwrap() - 1000.0).abs() < 30.0);
    assert!((m.mono_compat.unwrap() - 1.0).abs() < 1e-6);
    assert!(m.width.unwrap() < 1e-6);
}

#[test]
fn silence_returns_no_invented_level() {
    let m = measure(&vec![0.0f32; 48_000 * 2], 2, 48_000);
    assert_eq!(m.lufs_i, None);
    assert_eq!(m.true_peak_db, None);
    assert_eq!(m.sample_peak_db, None);
    assert_eq!(m.rms_db, None);
    assert_eq!(m.energy_db, None);
    assert_eq!(m.centroid_hz, None);
    assert_eq!(m.loop_seam, None);
    assert!(m.band_db.iter().all(|b| b.is_none()));
    assert!(m.channel_rms_db.iter().all(|b| b.is_none()));
    assert!(m.onsets.is_empty());

    // A short event has no integrated loudness but does have energy and peak.
    let blip = sine(2000.0, 48_000, 4_800, 0.5);
    let m = measure(&blip, 1, 48_000);
    assert_eq!(m.lufs_i, None, "100 ms is too short for integrated loudness");
    assert!(m.energy_db.is_some() && m.sample_peak_db.is_some());
}

// Scenario 4a: a click train yields onsets within one analysis hop.
#[test]
fn click_train_onsets_land_within_one_analysis_hop() {
    let rate = 48_000u32;
    let mut samples = vec![0.0f32; 3 * rate as usize];
    let clicks: Vec<u64> = (0..5).map(|i| 12_000 + i * 24_000).collect();
    for &c in &clicks {
        for i in 0..48 {
            samples[c as usize + i] = 0.8 * (1.0 - i as f32 / 48.0) * if i % 2 == 0 { 1.0 } else { -1.0 };
        }
    }
    let profile = analyze_buffer(&samples, 1, rate);
    let hop = profile.stft_hop as u64;
    assert_eq!(profile.onsets.len(), clicks.len(), "onsets: {:?}", profile.onsets);
    for (onset, click) in profile.onsets.iter().zip(&clicks) {
        assert!(
            onset.frame.abs_diff(*click) <= hop,
            "onset {} vs click {click}, hop {hop}",
            onset.frame
        );
    }
    let m = measure(&samples, 1, rate);
    assert_eq!(m.onset_count as usize, clicks.len());
}

fn decaying_hit(rng: &mut Lcg, rate: u32, tau_s: f64, len_s: f64) -> Vec<f32> {
    (0..(len_s * rate as f64) as usize)
        .map(|i| rng.next() * 0.7 * (-(i as f64 / rate as f64) / tau_s).exp() as f32)
        .collect()
}

// Scenario 4b: two hits separated by silence produce two edits with intact tails.
#[test]
fn two_hits_become_two_events_with_intact_tails() {
    let rate = 48_000u32;
    let mut rng = Lcg(3);
    let mut samples = vec![0.0f32; 4 * rate as usize];
    let starts = [24_000usize, 120_000usize];
    let tau = 0.06;
    for &s in &starts {
        let hit = decaying_hit(&mut rng, rate, tau, 1.2);
        for (i, v) in hit.iter().enumerate() {
            samples[s + i] = *v;
        }
    }
    let profile = analyze_buffer(&samples, 1, rate);
    let regions = plan_regions(&profile, &[]);
    let events: Vec<_> = regions.iter().filter(|r| r.kind == RegionKind::Event).collect();
    assert_eq!(events.len(), 2, "regions: {regions:?}");
    // The tail is intact when the edit runs past the point 40 dB below the hit.
    let tail_frames = (tau * (40.0f64 / 20.0 * std::f64::consts::LN_10) * rate as f64) as u64;
    for (event, start) in events.iter().zip(&starts) {
        let start = *start as u64;
        assert!(event.start_frame <= start, "attack clipped: {} > {start}", event.start_frame);
        assert!(start - event.start_frame <= rate as u64 / 20, "pre-roll too long");
        assert!(
            event.end_frame >= start + tail_frames,
            "tail clipped: {} < {}",
            event.end_frame,
            start + tail_frames
        );
    }
    assert!(events[0].end_frame <= starts[1] as u64, "first edit runs into the second hit");
    // The measured decay of the first edit is in the right range for tau = 60 ms.
    let first = events[0];
    let span = &samples[first.start_frame as usize..first.end_frame as usize];
    let m = measure(span, 1, rate);
    let decay = m.decay_ms.expect("a hit decays inside its edit");
    assert!((60.0..260.0).contains(&decay), "decay {decay} ms");
    assert!(m.attack_ms.unwrap() < 15.0);
}

// Scenario 4c: the PNG and the numeric view share their time origin.
#[test]
fn image_and_numeric_grid_share_a_time_origin() {
    let rate = 48_000u32;
    let frames = 2 * rate as usize;
    let click_at = 60_000usize;
    let mut samples = vec![0.0f32; frames];
    for i in 0..96 {
        samples[click_at + i] = 0.9 * if i % 2 == 0 { 1.0 } else { -1.0 };
    }
    let region_start = 480_000u64; // the span sits somewhere inside a longer source

    let profile = analyze_buffer(&samples, 1, rate);
    let grid = &profile.grid;
    let (cell, _) = grid
        .level_db
        .iter()
        .enumerate()
        .fold((0usize, f32::MIN), |acc, (i, v)| if *v > acc.1 { (i, *v) } else { acc });
    let numeric_frame = region_start + cell as u64 * grid.hop_frames as u64;

    let opts = ImageOptions { width: 400, height: 64, ..ImageOptions::default() };
    let (png_bytes, meta) = spectrogram_png(&samples, 1, rate, region_start, &opts).unwrap();
    assert_eq!(meta.start_frame, region_start);
    assert_eq!(meta.end_frame, region_start + frames as u64);
    let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height), (meta.width, meta.height));
    let mut columns = vec![0u64; info.width as usize];
    for (i, px) in buf[..info.buffer_size()].chunks_exact(3).enumerate() {
        columns[i % info.width as usize] += px.iter().map(|v| *v as u64).sum::<u64>();
    }
    let (bright, _) = columns
        .iter()
        .enumerate()
        .fold((0usize, 0u64), |acc, (i, v)| if *v > acc.1 { (i, *v) } else { acc });
    let image_frame = meta.start_frame + ((bright as f64 + 0.5) * meta.frames_per_px) as u64;

    let truth = region_start + click_at as u64;
    let tolerance = (grid.hop_frames as u64).max(meta.frames_per_px.ceil() as u64 * 4);
    assert!(numeric_frame.abs_diff(truth) <= grid.hop_frames as u64, "grid {numeric_frame} vs {truth}");
    assert!(image_frame.abs_diff(truth) <= tolerance, "image {image_frame} vs {truth}");
    assert!(image_frame.abs_diff(numeric_frame) <= tolerance + grid.hop_frames as u64);

    // The waveform image uses the same mapping.
    let (_, wave) = waveform_png(&samples, 1, rate, region_start, &opts).unwrap();
    assert_eq!(wave.start_frame, meta.start_frame);
    assert_eq!(wave.frames_per_px, meta.frames_per_px);
}

// Scenario 5: a seamless loop scores higher than one with a step at the boundary.
#[test]
fn seamless_loop_scores_above_a_stepped_boundary() {
    let rate = 48_000u32;
    // 440 Hz over exactly 2 s is 880 whole cycles: the end meets the start.
    let seamless = sine(440.0, rate, 2 * rate as usize, 0.5);
    // Cut a quarter cycle early so the last sample sits near the crest.
    let quarter_cycle = (rate as f64 / 440.0 / 4.0).round() as usize;
    let stepped = seamless[..seamless.len() - quarter_cycle].to_vec();

    let good = measure(&seamless, 1, rate).loop_seam.unwrap();
    let bad = measure(&stepped, 1, rate).loop_seam.unwrap();
    assert!(good > 0.9, "seamless score {good}");
    assert!(bad < 0.5, "stepped score {bad}");
    assert!(good > bad);

    // A level jump across the seam is also penalised.
    let mut fading = seamless.clone();
    let n = fading.len();
    for (i, v) in fading.iter_mut().enumerate() {
        *v *= 1.0 - 0.9 * i as f32 / n as f32;
    }
    let faded = measure(&fading, 1, rate).loop_seam.unwrap();
    assert!(faded < good, "faded {faded} vs seamless {good}");
}

// Scenario 6: region frames at 96 kHz map back to source frames exactly.
#[test]
fn region_frames_at_96k_map_back_to_source_frames_exactly() {
    let rate = 96_000u32;
    let frames = 12 * rate as usize + 4_321;
    // Each frame carries its own index so any offset error is visible.
    let ramp = |i: usize, c: usize| ((i * 2 + c) % 16_000_000) as f32 / 8_388_608.0 - 0.5;
    let samples: Vec<f32> = (0..frames).flat_map(|i| [ramp(i, 0), ramp(i, 1)]).collect();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ramp96.wav");
    write(&path, rate, 2, SampleFormat::Pcm24, &samples);

    let whole = decode_file(&path).unwrap();
    assert_eq!(whole.sample_rate, rate);
    assert_eq!(whole.frames(), frames as u64);
    for (start, end) in [(0u64, 1u64), (123_457, 987_653), (960_000, frames as u64), (frames as u64 - 7, frames as u64)] {
        let region = decode_region(&path, start, end).unwrap();
        assert_eq!(region.frames(), end - start);
        assert_eq!(region.samples, whole.slice(start, end), "region [{start}, {end})");
        // The first sample is the one written at that source frame.
        let expect = ramp(start as usize, 0);
        assert!((region.samples[0] - expect).abs() < 1e-6);
    }
    assert!(decode_region(&path, 10, frames as u64 + 1).is_err());

    // Planned regions are stated in source frames at the source rate.
    let profile = analyze_buffer(&whole.samples, whole.channels, whole.sample_rate);
    let regions = plan_regions(&profile, &[]);
    let windows: Vec<_> = regions.iter().filter(|r| r.kind == RegionKind::Window).collect();
    assert_eq!((windows[0].start_frame, windows[0].end_frame), (0, 960_000));
    assert_eq!(windows.last().unwrap().end_frame, frames as u64);
    assert!(regions.iter().all(|r| r.end_frame <= frames as u64 && r.start_frame < r.end_frame));

    // The mono 32 kHz feed for the embedding worker has the exact converted length.
    let mono = region_mono_at_rate(&path, 0, 960_000, 32_000).unwrap();
    assert_eq!(mono.len(), 320_000);
}

#[test]
fn truncated_data_is_rejected() {
    let rate = 48_000u32;
    let tone = sine(440.0, rate, rate as usize, 0.3);
    let bytes = sl_dsp::wav::wav_bytes(WavSpec { sample_rate: rate, channels: 1, format: SampleFormat::Pcm16 }, &tone, &[]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.wav");
    // The header still declares one second; half of the audio is missing.
    std::fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    assert!(decode_file(&path).is_err(), "a short decode must not pass as complete");
}

#[test]
fn steady_noise_yields_a_loop_candidate() {
    let rate = 16_000u32;
    let mut rng = Lcg(5);
    let samples: Vec<f32> = (0..12 * rate as usize).map(|_| rng.next() * 0.2).collect();
    let profile = analyze_buffer(&samples, 1, rate);
    let regions = plan_regions(&profile, &[]);
    let loops: Vec<_> = regions.iter().filter(|r| r.kind == RegionKind::Loop).collect();
    assert!(!loops.is_empty(), "steady noise should offer a loop: {regions:?}");
    assert!(loops[0].frames() >= 2 * rate as u64);
    assert!(loops[0].hints.steadiness_db.unwrap() <= 3.0);
}

/// Paul Kellet 7-pole pink noise filter over deterministic white noise, with a
/// gentle 30 Hz DC-blocker so sub-audible drift does not distort 100 ms RMS.
fn pink_noise(seed: u64, frames: usize, scale: f32) -> Vec<f32> {
    let mut rng = Lcg(seed);
    let (mut b0, mut b1, mut b2, mut b3, mut b4, mut b5, mut b6) =
        (0.0f64, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let (mut hp_x1, mut hp_y1) = (0.0f64, 0.0f64);
    let hp_r = 0.996;
    let mut out = Vec::with_capacity(frames);
    // Warm up filter state before recording samples.
    for i in 0..(frames + 4096) {
        let white = rng.next() as f64;
        b0 = 0.99886 * b0 + white * 0.0555179;
        b1 = 0.99332 * b1 + white * 0.0750759;
        b2 = 0.96900 * b2 + white * 0.1538520;
        b3 = 0.86650 * b3 + white * 0.3104856;
        b4 = 0.55000 * b4 + white * 0.5329522;
        b5 = -0.7616 * b5 - white * 0.0168980;
        let pink = (b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362) * 0.11;
        b6 = white * 0.115926;
        let hp = pink - hp_x1 + hp_r * hp_y1;
        hp_x1 = pink;
        hp_y1 = hp;
        if i >= 4096 {
            out.push((hp as f32) * scale);
        }
    }
    out
}

#[test]
fn steady_pink_bed_scores_high_stationarity() {
    fn assert_traits<T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug + Clone + PartialEq>() {}
    assert_traits::<BedStationarity>();
    assert_traits::<SpikeEvent>();

    let rate = 48_000u32;
    let frames = 10 * rate as usize;
    let mono = pink_noise(42, frames, 0.15);
    let samples = stereo(&mono);

    let st = measure_bed_stationarity(&samples, 2, rate);
    assert_eq!(st.window_ms, 100.0);
    assert_eq!(st.hop_ms, 50.0);
    assert_eq!(st.window_count, 199);
    assert_eq!(st.salient_spike_count, 0, "unexpected spikes: {:?}", st.salient_spikes);
    assert!(st.salient_spikes.is_empty());
    assert!(
        st.stationarity_score >= 0.85,
        "steady pink bed should score >= 0.85, got {} (std={:?}, p2m={:?})",
        st.stationarity_score,
        st.rms_std_db,
        st.peak_to_median_db
    );
    assert!(st.rms_std_db.unwrap() < 2.0, "rms_std_db {:?}", st.rms_std_db);
    assert!(st.peak_to_median_db.unwrap() < 4.5, "peak_to_median_db {:?}", st.peak_to_median_db);
    assert!(st.rms_p95_dbfs.unwrap() >= st.rms_median_dbfs.unwrap());
    assert!(st.max_100ms_dbfs.unwrap() >= st.rms_p95_dbfs.unwrap());
    assert!(st.max_100ms_at_s.is_some());
}

#[test]
fn hidden_gulp_burst_in_quiet_bed_is_detected_and_penalized() {
    let rate = 48_000u32;
    let frames = 10 * rate as usize;
    let steady_bed = pink_noise(101, frames, 0.05);
    let steady = measure_bed_stationarity(&steady_bed, 1, rate);

    // Inject a +15 dB splash/gulp burst (~140 ms) centered around t = 4.0 s.
    let mut with_gulp = steady_bed.clone();
    let burst_gain = 10.0f64.powf(15.0 / 20.0) as f32;
    let burst_start = (3.93 * rate as f64) as usize;
    let burst_len = (0.14 * rate as f64) as usize;
    let mut rng = Lcg(777);
    let bed_rms = (steady_bed.iter().map(|&x| (x as f64).powi(2)).sum::<f64>()
        / steady_bed.len() as f64)
        .sqrt() as f32;
    // White noise in [-1, 1] has RMS 1/sqrt(3). Scale so the burst is +15 dB over the bed.
    let noise_amp = bed_rms * burst_gain * 3.0f32.sqrt();
    for i in 0..burst_len {
        let env = (PI * i as f64 / burst_len as f64).sin().powf(0.25) as f32;
        with_gulp[burst_start + i] += rng.next() * noise_amp * env;
    }

    let gulp = measure_bed_stationarity(&with_gulp, 1, rate);
    assert!(
        gulp.stationarity_score < steady.stationarity_score - 0.35,
        "gulp score {} should be far below steady score {}",
        gulp.stationarity_score,
        steady.stationarity_score
    );
    assert!(
        gulp.stationarity_score < 0.5,
        "gulp score {} should rank low",
        gulp.stationarity_score
    );

    let max_at = gulp.max_100ms_at_s.expect("max_100ms_at_s");
    assert!(
        (max_at - 4.0).abs() <= 0.15,
        "max_100ms_at_s {max_at} not within ±0.15 s of 4.0 s"
    );
    assert_eq!(
        gulp.salient_spike_count, 1,
        "one splash should count as 1 spike, got {:?}",
        gulp.salient_spikes
    );
    assert_eq!(gulp.salient_spikes.len(), 1);
    assert!((gulp.salient_spikes[0].at_s - 4.0).abs() <= 0.15);

    let p2m = gulp.peak_to_median_db.expect("peak_to_median_db");
    assert!(
        (p2m - 15.0).abs() <= 2.5,
        "expected peak_to_median_db near 15 dB, got {p2m}"
    );
    assert!(
        (gulp.salient_spikes[0].excess_db - p2m).abs() < 1e-6,
        "strongest spike excess should match peak_to_median_db"
    );
}

#[test]
fn cyclic_revving_modulation_depresses_stationarity_and_raises_std() {
    let rate = 48_000u32;
    let frames = 10 * rate as usize;
    let base = pink_noise(202, frames, 0.12);
    let steady = measure_bed_stationarity(&base, 1, rate);

    // 0.75 Hz pumping modulation swinging ±8 dB.
    let revving: Vec<f32> = base
        .iter()
        .enumerate()
        .map(|(i, &s)| {
            let t = i as f64 / rate as f64;
            let mod_db = 8.0 * (2.0 * PI * 0.75 * t).sin();
            let gain = 10.0f64.powf(mod_db / 20.0) as f32;
            s * gain
        })
        .collect();

    let rev = measure_bed_stationarity(&revving, 1, rate);
    assert!(
        rev.rms_std_db.unwrap() > steady.rms_std_db.unwrap() + 3.0,
        "revving std {:?} should greatly exceed steady std {:?}",
        rev.rms_std_db,
        steady.rms_std_db
    );
    assert!(
        rev.stationarity_score < steady.stationarity_score - 0.4,
        "revving score {} should be much lower than steady {}",
        rev.stationarity_score,
        steady.stationarity_score
    );
    assert!(rev.stationarity_score < 0.4, "revving score {}", rev.stationarity_score);
}

#[test]
fn bed_stationarity_handles_silence_empty_short_and_multichannel_inputs() {
    // Empty buffer.
    let empty = measure_bed_stationarity(&[], 2, 48_000);
    assert_eq!(empty.window_ms, 100.0);
    assert_eq!(empty.hop_ms, 50.0);
    assert_eq!(empty.window_count, 0);
    assert_eq!(empty.rms_median_dbfs, None);
    assert_eq!(empty.rms_p95_dbfs, None);
    assert_eq!(empty.max_100ms_dbfs, None);
    assert_eq!(empty.max_100ms_at_s, None);
    assert_eq!(empty.peak_to_median_db, None);
    assert_eq!(empty.rms_std_db, None);
    assert_eq!(empty.salient_spike_count, 0);
    assert!(empty.salient_spikes.is_empty());
    assert_eq!(empty.stationarity_score, 0.0);

    // Full silence.
    let silent = measure_bed_stationarity(&vec![0.0f32; 48_000 * 2], 2, 48_000);
    assert_eq!(silent.rms_median_dbfs, None);
    assert_eq!(silent.rms_p95_dbfs, None);
    assert_eq!(silent.max_100ms_dbfs, None);
    assert_eq!(silent.max_100ms_at_s, None);
    assert_eq!(silent.peak_to_median_db, None);
    assert_eq!(silent.rms_std_db, None);
    assert_eq!(silent.salient_spike_count, 0);
    assert!(silent.salient_spikes.is_empty());
    assert_eq!(silent.stationarity_score, 0.0);

    // Zero channels / zero sample rate never panic.
    assert_eq!(measure_bed_stationarity(&[0.5, 0.5], 0, 48_000).stationarity_score, 0.0);
    assert_eq!(measure_bed_stationarity(&[0.5, 0.5], 1, 0).stationarity_score, 0.0);

    // Single-sample input (< 100 ms): full clip window at 0.0 s.
    let single = measure_bed_stationarity(&[0.25], 1, 48_000);
    assert_eq!(single.window_count, 1);
    assert_eq!(single.max_100ms_at_s, Some(0.0));
    assert!((single.max_100ms_dbfs.unwrap() - (-12.0412)).abs() < 0.05);
    assert_eq!(single.peak_to_median_db, Some(0.0));
    assert_eq!(single.rms_std_db, Some(0.0));

    // Short 40 ms clip (< 100 ms) in 4-channel interleaved audio (+ 1 trailing sample).
    let rate = 48_000u32;
    let short_frames = (0.04 * rate as f64) as usize;
    let mut quad = vec![0.1f32; short_frames * 4];
    quad.push(0.9); // unaligned trailing sample should be ignored safely
    let short = measure_bed_stationarity(&quad, 4, rate);
    assert_eq!(short.window_count, 1);
    assert_eq!(short.max_100ms_at_s, Some(0.0));
    assert!((short.max_100ms_dbfs.unwrap() - (-20.0)).abs() < 0.05);
}

#[test]
fn salient_spikes_enforce_spacing_sorting_and_top_five_limit() {
    let rate = 48_000u32;
    let frames = 10 * rate as usize;
    let mut samples = vec![0.02f32; frames];
    let mut rng = Lcg(99);
    for s in &mut samples {
        *s = rng.next() * 0.02;
    }
    let bed_rms = (samples.iter().map(|&x| (x as f64).powi(2)).sum::<f64>()
        / samples.len() as f64)
        .sqrt() as f32;

    // Place 7 distinct spikes 1 s apart with ascending strengths (+8..+20 dB).
    let spike_times = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
    let spike_dbs = [8.0, 10.0, 12.0, 14.0, 16.0, 18.0, 20.0];
    for (&t, &db) in spike_times.iter().zip(&spike_dbs) {
        let start = (t * rate as f64) as usize;
        let len = (0.12 * rate as f64) as usize;
        let amp = bed_rms * 10.0f64.powf(db / 20.0) as f32 * 3.0f32.sqrt();
        for i in 0..len {
            samples[start + i] += rng.next() * amp;
        }
    }

    let st = measure_bed_stationarity(&samples, 1, rate);
    assert_eq!(st.salient_spike_count, 7);
    assert_eq!(st.salient_spikes.len(), 5);
    // Sorted by excess_db descending.
    for w in st.salient_spikes.windows(2) {
        assert!(w[0].excess_db >= w[1].excess_db);
    }
    // Every pair spaced at least 250 ms apart.
    for i in 0..st.salient_spikes.len() {
        for j in (i + 1)..st.salient_spikes.len() {
            assert!((st.salient_spikes[i].at_s - st.salient_spikes[j].at_s).abs() >= 0.250 - 1e-6);
        }
    }
    // Strongest spike is the +20 dB burst at t = 7.0 s.
    assert!((st.salient_spikes[0].at_s - 7.0).abs() <= 0.15);
}
