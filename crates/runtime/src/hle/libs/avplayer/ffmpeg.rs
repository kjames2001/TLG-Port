//! FFmpeg (Linux) demux/decode for AvPlayer sources, the `target_os = "linux"`
//! sibling of `mf.rs` (Media Foundation on Windows). H.264 video is decoded to
//! NV12 and audio (AAC) to interleaved 16-bit PCM, through independent decoders
//! fed from one demuxer with per-stream packet queues, so video and audio are
//! pulled at their own pace.
//!
//! The public surface is identical to `mf.rs` (VideoInfo/AudioInfo/StreamDesc/
//! MediaInfo/VideoFrame/AudioFrame, `probe`, `Decoder::open`, `video_eof`,
//! `audio_eof`, `next_video`, `next_audio`, `rewind`) and every field keeps the
//! same meaning: `frame_w`/`frame_h` are the decoded (16-row-aligned) sizes,
//! `width`/`height` the visible sizes, `fps_num`/`fps_den` the frame-rate
//! fraction, `sample_rate`/`channels` the audio layout, and all `ts_ms`/
//! `duration_ms` values are milliseconds (FFmpeg time base is 100 ns units).
//!
//! Streams are reported in file order (as AvPlayer numbers them). Video frames
//! are repacked to `frame_w`-pitch NV12 (matching `mf.rs`) and audio to
//! interleaved S16 PCM; both are produced even when the decoder's native format
//! differs (via software scaling / resampling).

use std::collections::VecDeque;
use std::path::Path;

use ffmpeg_next::codec::decoder;
use ffmpeg_next::frame;
use ffmpeg_next::format;
use ffmpeg_next::software::{resampling, scaling};
use ffmpeg_next::util::format as ff_format;
use ffmpeg_next::util::media;
use ffmpeg_next::{ChannelLayout, Error, Packet, Rational};

#[derive(Clone, Copy, Debug, Default)]
pub struct VideoInfo {
    /// Decoded frame size (may include alignment rows).
    pub frame_w: u32,
    pub frame_h: u32,
    /// Visible size (e.g. 1920x1080).
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioInfo {
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct StreamDesc {
    pub video: bool,
    /// Stream index (FFmpeg's stream number; matches `mf.rs`'s numbering).
    pub mf_index: u32,
    pub v: VideoInfo,
    pub a: AudioInfo,
}

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration_ms: u64,
    /// In file track order.
    pub streams: Vec<StreamDesc>,
}

pub struct VideoFrame {
    pub ts_ms: u64,
    /// NV12: `frame_h` luma rows of `frame_w` bytes followed by `frame_h / 2`
    /// interleaved chroma rows.
    pub data: Vec<u8>,
}

pub struct AudioFrame {
    pub ts_ms: u64,
    /// Interleaved signed 16-bit PCM.
    pub pcm: Vec<u8>,
}

fn startup() -> Result<(), String> {
    static STARTED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();
    STARTED
        .get_or_init(|| {
            ffmpeg_next::init()
                .map_err(|e| {
                    crate::warn!("avplayer: could not initialize FFmpeg ({e}); media is unavailable");
                    e.to_string()
                })
        })
        .clone()
}

/// Builds a codec context for `params`'s codec id. A context built from
/// parameters alone (`avcodec_alloc_context3(NULL)`) leaves `codec_id` unset, so
/// `avcodec_open2(ctx, NULL)` cannot locate the codec; the codec is supplied
/// explicitly. The caller may still tweak context fields (e.g. the requested
/// sample format) before `open`.
fn decoder_context(params: &ffmpeg_next::codec::Parameters) -> Result<ffmpeg_next::codec::Context, Error> {
    let codec = decoder::find(params.id())
        .ok_or(Error::DecoderNotFound)?;
    let mut ctx = ffmpeg_next::codec::Context::new_with_codec(codec);
    ctx.set_parameters(params.clone())?;
    Ok(ctx)
}

/// Opens a throw-away decoder for `params`'s codec id.
fn open_decoder(params: &ffmpeg_next::codec::Parameters) -> Result<decoder::Opened, Error> {
    let ctx = decoder_context(params)?;
    ctx.decoder().open()
}

fn eagain(e: &Error) -> bool {
    matches!(*e, Error::Other { errno } if errno == libc::EAGAIN)
}

/// Reads a stream's codec parameters through a throw-away decoder so geometry is
/// reported via the high-level API (stable across FFmpeg versions, unlike the
/// raw `AVCodecParameters` field layout, which changed between 5 and 7). Only
/// the decoder for the stream's own medium is opened, so the report is
/// (width, height) for video or (sample_rate, channels) for audio, with the
/// other pair left at 0.
fn stream_params(stream: &ffmpeg_next::Stream, video: bool) -> (u32, u32, u32, u32) {
    let params = stream.parameters();
    let (width, height, rate, channels) = if video {
        match open_decoder(&params).and_then(|o| o.video()) {
            Ok(v) => (v.width(), v.height(), 0, 0),
            Err(e) => {
                crate::warn!("avplayer: could not open a video decoder for probe ({e}); geometry is 0");
                (0, 0, 0, 0)
            }
        }
    } else {
        match open_decoder(&params).and_then(|o| o.audio()) {
            Ok(a) => (0, 0, a.rate(), a.channels() as u32),
            Err(e) => {
                crate::warn!("avplayer: could not open an audio decoder for probe ({e}); layout is 0");
                (0, 0, 0, 0)
            }
        }
    };
    (width, height, rate, channels)
}

/// Enumerates the streams of `path`.
pub fn probe(path: &Path) -> Result<MediaInfo, String> {
    startup()?;
    let input = format::input(path).map_err(|e| format!("open input: {e}"))?;
    let mut info = MediaInfo::default();
    let streams: Vec<_> = input.streams().collect();
    let mut duration_ms = 0u64;
    for stream in &streams {
        let idx = stream.index() as u32;
        let medium = stream.parameters().medium();
        let tb = stream.time_base();
        let dur = stream.duration();
        if dur > 0 && tb.1 > 0 {
            let dms = (((dur as i128) * (tb.0 as i128) * 1000) / (tb.1 as i128)) as u64;
            duration_ms = duration_ms.max(dms);
        }
        let (width, height, rate, channels) = if medium == media::Type::Video {
            stream_params(stream, true)
        } else if medium == media::Type::Audio {
            stream_params(stream, false)
        } else {
            (0, 0, 0, 0)
        };
        if medium == media::Type::Video {
            let fps = stream.avg_frame_rate();
            let (num, den) = if fps.0 != 0 {
                (fps.0.max(1) as u32, fps.1.max(1) as u32)
            } else {
                (30, 1)
            };
            let v = VideoInfo {
                frame_w: width,
                frame_h: height,
                width,
                height,
                fps_num: num,
                fps_den: den,
            };
            info.streams.push(StreamDesc { video: true, mf_index: idx, v, a: AudioInfo::default() });
        } else if medium == media::Type::Audio {
            let a = AudioInfo { channels, sample_rate: rate };
            info.streams.push(StreamDesc { video: false, mf_index: idx, v: VideoInfo::default(), a });
        }
    }
    info.duration_ms = duration_ms;
    Ok(info)
}

pub struct Decoder {
    input: format::context::Input,
    video_dec: Option<decoder::Video>,
    audio_dec: Option<decoder::Audio>,
    audio_swr: Option<resampling::Context>,
    audio_layout: ChannelLayout,
    video_pkts: VecDeque<Packet>,
    audio_pkts: VecDeque<Packet>,
    video_tb: Rational,
    audio_tb: Rational,
    /// Container stream indices of the selected streams (packet routing).
    video_index: Option<usize>,
    audio_index: Option<usize>,
    /// Decoded video geometry.
    pub video_info: VideoInfo,
    video_scaler: Option<scaling::Context>,
    video_src_w: u32,
    video_src_h: u32,
    video_eof: bool,
    audio_eof: bool,
    video_eof_sent: bool,
    audio_eof_sent: bool,
}

fn ms(tb: Rational, ts: i64) -> u64 {
    if tb.1 == 0 {
        return 0;
    }
    // FFmpeg `pts` is in the stream time base (num/den seconds per tick), unlike
    // Media Foundation's 100 ns units; convert seconds to milliseconds.
    (((ts.max(0) as i128) * (tb.0 as i128) * 1000) / (tb.1 as i128)) as u64
}

/// Copies an NV12 frame (luma plane, interleaved chroma plane, each with its
/// own line stride) into a contiguous `w`-pitch buffer of `h * 3 / 2` bytes:
/// `h` luma rows then `h / 2` chroma rows, the layout `mf.rs` produces.
fn pack_nv12_planes(f: &frame::Video, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3 / 2];
    for (plane, rows, dst0) in [(0usize, h, 0usize), (1, h / 2, w * h)] {
        let src = f.data(plane);
        let stride = f.stride(plane);
        for y in 0..rows {
            let s = y * stride;
            if s + w <= src.len() {
                out[dst0 + y * w..dst0 + (y + 1) * w].copy_from_slice(&src[s..s + w]);
            }
        }
    }
    out
}

/// Rebuilds `frame` as `w`-pitch NV12, converting through `scaler` when the
/// decoder's format is not NV12.
fn pack_nv12(frame: &frame::Video, w: u32, h: u32, scaler: Option<&mut scaling::Context>) -> Vec<u8> {
    if frame.format() == ff_format::Pixel::NV12 {
        return pack_nv12_planes(frame, w as usize, h as usize);
    }
    let Some(s) = scaler else {
        crate::warn!("avplayer: the video frame is not NV12 and no scaler is available; it is zero-filled");
        return vec![0u8; (w as usize) * (h as usize) * 3 / 2];
    };
    let mut scaled = frame::Video::empty();
    if let Err(e) = s.run(frame, &mut scaled) {
        crate::warn!("avplayer: could not scale the video frame to NV12 ({e}); it is zero-filled");
        return vec![0u8; (w as usize) * (h as usize) * 3 / 2];
    }
    pack_nv12_planes(&scaled, w as usize, h as usize)
}

impl Decoder {
    /// Opens decoders for the selected streams (indices into `info.streams`).
    pub fn open(path: &Path, info: &MediaInfo, video: Option<usize>, audio: Option<usize>) -> Result<Decoder, String> {
        startup()?;
        let input = format::input(path).map_err(|e| format!("open input: {e}"))?;
        let streams = input.streams().collect::<Vec<_>>();

        // Gather owned metadata from the (borrowed) streams before `input` is
        // moved into the Decoder, since each Stream borrows from it.
        struct Spec {
            params: ffmpeg_next::codec::Parameters,
            tb: Rational,
            fps: Rational,
            desc: StreamDesc,
        }
        let vspec: Option<Spec> = video.and_then(|i| info.streams.get(i)).map(|i| {
            let st = streams.get(i.mf_index as usize).expect("video stream present");
            Spec {
                params: st.parameters().clone(),
                tb: st.time_base(),
                fps: st.avg_frame_rate(),
                desc: i.clone(),
            }
        });
        let aspec: Option<Spec> = audio.and_then(|i| info.streams.get(i)).map(|i| {
            let st = streams.get(i.mf_index as usize).expect("audio stream present");
            Spec {
                params: st.parameters().clone(),
                tb: st.time_base(),
                fps: st.avg_frame_rate(),
                desc: i.clone(),
            }
        });
        let vinfo = vspec.as_ref().map(|s| s.desc.v);
        drop(streams);
        let mut d = Decoder {
            input,
            video_dec: None,
            audio_dec: None,
            audio_swr: None,
            audio_layout: ChannelLayout::default(2),
            video_pkts: VecDeque::new(),
            audio_pkts: VecDeque::new(),
            video_tb: Rational::new(1, 1),
            audio_tb: Rational::new(1, 1),
            video_index: None,
            audio_index: None,
            video_info: VideoInfo::default(),
            video_scaler: None,
            video_src_w: 0,
            video_src_h: 0,
            video_eof: false,
            audio_eof: false,
            video_eof_sent: false,
            audio_eof_sent: false,
        };
        if let Some(spec) = vspec {
            if spec.desc.v.frame_w == 0 || spec.desc.v.frame_h == 0 {
                crate::warn!("avplayer: video stream {} has no geometry; video is unavailable", spec.desc.mf_index);
                return Err(format!("video stream {} has no geometry", spec.desc.mf_index));
            }
            let ctx = decoder_context(&spec.params)
                .map_err(|e| format!("video context: {e}"))?;
            let dec = ctx
                .decoder()
                .open()
                .map_err(|e| format!("open video decoder: {e}"))?
                .video()
                .map_err(|e| e.to_string())?;
            let (fw, fh) = (dec.width(), dec.height());
            let (num, den) = if spec.fps.0 != 0 {
                (spec.fps.0.max(1) as u32, spec.fps.1.max(1) as u32)
            } else {
                (30, 1)
            };
            d.video_info = VideoInfo {
                frame_w: fw,
                frame_h: fh,
                width: vinfo.unwrap().width.max(1),
                height: vinfo.unwrap().height.max(1),
                fps_num: num,
                fps_den: den,
            };
            d.video_src_w = fw;
            d.video_src_h = fh;
            d.video_tb = spec.tb;
            d.video_index = Some(spec.desc.mf_index as usize);
            if dec.format() != ff_format::Pixel::NV12 {
                d.video_scaler = Some(
                    scaling::Context::get(
                        dec.format(),
                        fw,
                        fh,
                        ff_format::Pixel::NV12,
                        fw,
                        fh,
                        scaling::Flags::BICUBIC,
                    )
                    .map_err(|e| format!("video scaler: {e}"))?,
                );
            }
            d.video_dec = Some(dec);
        }
        if let Some(spec) = aspec {
            if spec.desc.a.channels == 0 || spec.desc.a.sample_rate == 0 {
                crate::warn!("avplayer: audio stream {} has no layout; audio is unavailable", spec.desc.mf_index);
                return Err(format!("audio stream {} has no layout", spec.desc.mf_index));
            }
            let ctx = decoder_context(&spec.params)
                .map_err(|e| format!("audio context: {e}"))?;
            let dec = ctx
                .decoder()
                .open()
                .map_err(|e| format!("open audio decoder: {e}"))?
                .audio()
                .map_err(|e| e.to_string())?;
            let rate = dec.rate();
            let channels = dec.channels() as i32;
            let layout = if channels > 0 {
                ChannelLayout::default(channels)
            } else {
                ChannelLayout::default(2)
            };
            // The decoder emits its native sample format (e.g. planar float for
            // AAC); the resampler converts it to interleaved S16 PCM.
            let in_fmt = if dec.format() == ff_format::Sample::None {
                ff_format::Sample::F32(ff_format::sample::Type::Planar)
            } else {
                dec.format()
            };
            let swr = resampling::Context::get(
                in_fmt,
                layout,
                rate,
                ff_format::Sample::I16(ff_format::sample::Type::Packed),
                layout,
                rate,
            )
            .map_err(|e| format!("audio resampler: {e}"))?;
            d.audio_tb = spec.tb;
            d.audio_index = Some(spec.desc.mf_index as usize);
            d.audio_layout = layout;
            d.audio_swr = Some(swr);
            d.audio_dec = Some(dec);
        }
        Ok(d)
    }

    pub fn video_eof(&self) -> bool {
        self.video_dec.is_none() || self.video_eof
    }
    pub fn audio_eof(&self) -> bool {
        self.audio_dec.is_none() || self.audio_eof
    }

    /// Next decoded video frame, repacked to `frame_w` pitch NV12.
    pub fn next_video(&mut self) -> Result<Option<VideoFrame>, String> {
        if self.video_dec.is_none() || self.video_eof {
            return Ok(None);
        }
        let dec = self.video_dec.as_mut().unwrap();
        let input = &mut self.input;
        let vpkt = &mut self.video_pkts;
        let apkt = &mut self.audio_pkts;
        let scaler = self.video_scaler.as_mut();
        let (w, h) = (self.video_src_w, self.video_src_h);
        let tb = self.video_tb;
        let (vi, ai) = (self.video_index, self.audio_index);

        let mut result = None;
        loop {
            let mut f = frame::Video::empty();
            match dec.receive_frame(&mut f) {
                Ok(()) => {
                    let ts = ms(tb, f.pts().unwrap_or(0));
                    result = Some(VideoFrame { ts_ms: ts, data: pack_nv12(&f, w, h, scaler) });
                    break;
                }
                Err(Error::Eof) => {
                    self.video_eof = true;
                    break;
                }
                Err(e) if eagain(&e) => {}
                Err(e) => {
                    crate::error!("avplayer: video decode: {e}");
                    self.video_eof = true;
                    break;
                }
            }
            // The decoder needs more input: pull the next video packet from the
            // demuxer, routing any audio packet to the audio queue in between.
            let mut found = false;
            let mut demux_done = false;
            while !found && !demux_done {
                let mut p = Packet::empty();
                match p.read(input) {
                    Ok(()) => {
                        if Some(p.stream()) == vi {
                            vpkt.push_back(p);
                            found = true;
                        } else if Some(p.stream()) == ai {
                            apkt.push_back(p);
                        }
                    }
                    Err(_) => demux_done = true,
                }
            }
            if vpkt.is_empty() {
                if !self.video_eof_sent {
                    self.video_eof_sent = true;
                    dec.send_eof().ok();
                } else {
                    self.video_eof = true;
                    break;
                }
            } else if let Some(p) = vpkt.pop_front() {
                if let Err(e) = dec.send_packet(&p) {
                    crate::error!("avplayer: video decode: {e}");
                    self.video_eof = true;
                    break;
                }
            }
        }
        Ok(result)
    }

    pub fn next_audio(&mut self) -> Result<Option<AudioFrame>, String> {
        if self.audio_dec.is_none() || self.audio_eof {
            return Ok(None);
        }
        let dec = self.audio_dec.as_mut().unwrap();
        let input = &mut self.input;
        let apkt = &mut self.audio_pkts;
        let vpkt = &mut self.video_pkts;
        let tb = self.audio_tb;
        let swr = self.audio_swr.as_mut().ok_or_else(|| "no audio resampler".to_string())?;
        let (vi, ai) = (self.video_index, self.audio_index);
        let channels = self.audio_layout.channels().max(1) as usize;

        let mut result = None;
        loop {
            let mut f = frame::Audio::empty();
            match dec.receive_frame(&mut f) {
                Ok(()) => {
                    let ts = ms(tb, f.pts().unwrap_or(0));
                    let mut out = frame::Audio::empty();
                    if let Err(e) = swr.run(&f, &mut out) {
                        crate::error!("avplayer: audio resample: {e}");
                    } else {
                        // (The plane is padded to the line size: only
                        // samples x channels x 2 bytes are audio.)
                        let n = (out.samples() * channels * 2).min(out.data(0).len());
                        result = Some(AudioFrame { ts_ms: ts, pcm: out.data(0)[..n].to_vec() });
                    }
                    break;
                }
                Err(Error::Eof) => {
                    self.audio_eof = true;
                    break;
                }
                Err(e) if eagain(&e) => {}
                Err(e) => {
                    crate::error!("avplayer: audio decode: {e}");
                    self.audio_eof = true;
                    break;
                }
            }
            // The decoder needs more input: pull the next audio packet, routing
            // any video packet to the video queue in between.
            let mut found = false;
            let mut demux_done = false;
            while !found && !demux_done {
                let mut p = Packet::empty();
                match p.read(input) {
                    Ok(()) => {
                        if Some(p.stream()) == ai {
                            apkt.push_back(p);
                            found = true;
                        } else if Some(p.stream()) == vi {
                            vpkt.push_back(p);
                        }
                    }
                    Err(_) => demux_done = true,
                }
            }
            if apkt.is_empty() {
                if !self.audio_eof_sent {
                    self.audio_eof_sent = true;
                    dec.send_eof().ok();
                } else {
                    self.audio_eof = true;
                    break;
                }
            } else if let Some(p) = apkt.pop_front() {
                if let Err(e) = dec.send_packet(&p) {
                    crate::error!("avplayer: audio decode: {e}");
                    self.audio_eof = true;
                    break;
                }
            }
        }
        Ok(result)
    }

    /// Seeks the readers back to the start (looping).
    pub fn rewind(&mut self) -> Result<(), String> {
        self.input.seek(0, ..).map_err(|e| format!("seek: {e}"))?;
        self.input.clear_eof();
        self.video_pkts.clear();
        self.audio_pkts.clear();
        if let Some(d) = self.video_dec.as_mut() {
            d.flush();
        }
        if let Some(d) = self.audio_dec.as_mut() {
            d.flush();
        }
        if let Some(s) = self.audio_swr.as_mut() {
            s.flush(&mut frame::Audio::empty()).ok();
        }
        self.video_eof = false;
        self.audio_eof = false;
        self.video_eof_sent = false;
        self.audio_eof_sent = false;
        Ok(())
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;

    /// Decodes a tiny file generated with the `ffmpeg` CLI when it is present
    /// (no network, no binary files committed to the repo).
    #[test]
    fn decode_generated_sample() {
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x64:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(std::env::temp_dir().join(format!("tlg_avplayer_test_{}.mp4", std::process::id())))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        if cmd.status().map(|s| s.success()).unwrap_or(false) != true {
            eprintln!("avplayer test: ffmpeg CLI unavailable, skipping");
            return;
        }
        let file = std::env::temp_dir().join(format!("tlg_avplayer_test_{}.mp4", std::process::id()));
        let path = file.as_path();
        let info = probe(path).expect("probe of generated sample");
        assert!(!info.streams.is_empty(), "probe found no streams");
        let v = info.streams.iter().position(|d| d.video);
        let a = info.streams.iter().position(|d| !d.video);
        let mut d = Decoder::open(path, &info, v, a).expect("open of generated sample");
        let mut frames = 0;
        while frames < 5 {
            match d.next_video() {
                Ok(Some(_)) => frames += 1,
                Ok(None) => break,
                Err(e) => {
                    eprintln!("avplayer test: video error: {e}");
                    break;
                }
            }
        }
        let mut pcm = 0;
        while let Ok(Some(f)) = d.next_audio() {
            assert_eq!(f.pcm.len() % 2, 0);
            pcm += f.pcm.len();
        }
        let _ = std::fs::remove_file(path);
        assert!(frames > 0, "decoded no video frames from generated sample");
        assert_eq!(d.video_info.frame_w, 64);
        // ~1 s of 48 kHz mono S16 (AAC priming and padding aside).
        assert!(pcm > 80_000 && pcm < 110_000, "pcm bytes {pcm}");
    }
}
