use serde::Serialize;
use std::collections::VecDeque;
use std::ffi::CStr;
use std::ffi::CString;
use std::os::raw::c_char;
use webm_iterable::matroska_spec::MatroskaSpec;
use webm_iterable::WebmIterator;

extern "C" {
    fn init_audio(
        codec_name: *const c_char,
        sample_rate: i32,
        channels: i32,
        source_channels: i32,
        extradata: *const u8,
        extradata_size: i32,
    ) -> i32;

    fn decode_audio(
        data_ptr: *const u8,
        data_size: i32,
        pts: i64,
        trim_start: u32,
        trim_end: u32,
    ) -> i32;
    fn get_decoded_audio_dts() -> i64;

    fn free_audio();
    fn reset_audio();
    fn flush_audio() -> i32;
    fn audio_error_message(code: i32) -> *const c_char;
}

// Destoy the ffmpeg instance the exact millisecond a struct is destroyed
impl Drop for Demuxer {
    fn drop(&mut self) {
        unsafe {
            free_audio();
        }
    }
}

#[derive(Serialize)]
pub struct MkvTrackInfo {
    pub track_number: u64,
    pub track_type: String,
    pub name: String,
    pub codec_id: String,
    pub default_duration: u64,
    pub codec_string: String,
    pub width: u64,
    pub height: u64,
    pub language: String,
    pub sample_rate: f64,
    pub channels: u64,
    pub codec_private: Vec<u8>,
    pub native_mp4: bool,
    pub codec_delay_ns: u64,
    pub seek_pre_roll_ns: u64,
}

struct HevcConfig {
    data: Vec<u8>,
    codec_string: String,
    nal_length_size: usize,
    hvc1: bool,
    parameter_sets: Vec<Vec<u8>>,
}

impl HevcConfig {
    fn parse(private: &[u8]) -> Result<Self, String> {
        if private.len() < 23 || private[0] != 1 {
            return Err("Invalid HEVC decoder configuration record".into());
        }
        let nal_length_size = (private[21] & 3) as usize + 1;
        if nal_length_size == 3 {
            return Err("Invalid HEVC NAL length size".into());
        }
        let mut data = private.to_vec();
        let mut parameter_sets = Vec::new();
        let mut array_headers = Vec::new();
        let mut present = 0u8;
        let mut offset = 23;
        for _ in 0..private[22] {
            if offset + 3 > private.len() {
                return Err("Truncated HEVC parameter array".into());
            }
            let array_header = offset;
            let nal_type = private[offset] & 0x3f;
            let count = u16::from_be_bytes([private[offset + 1], private[offset + 2]]);
            offset += 3;
            for _ in 0..count {
                if offset + 2 > private.len() {
                    return Err("Truncated HEVC parameter length".into());
                }
                let length = u16::from_be_bytes([private[offset], private[offset + 1]]) as usize;
                offset += 2;
                if length < 2 || length > private.len() - offset {
                    return Err("Invalid HEVC parameter length".into());
                }
                let nal = &private[offset..offset + length];
                if (nal[0] >> 1) & 0x3f != nal_type {
                    return Err("HEVC parameter array type mismatch".into());
                }
                if (32..=34).contains(&nal_type) {
                    present |= 1 << (nal_type - 32);
                    parameter_sets.push(nal.to_vec());
                }
                offset += length;
            }
            if (32..=34).contains(&nal_type) {
                array_headers.push(array_header);
            }
        }
        if offset != private.len() {
            return Err("Unexpected trailing HEVC configuration data".into());
        }
        // hvc1 requires VPS/SPS/PPS in hvcC, complete arrays, and no in-band
        // parameter sets. Keep hev1 when the configuration lacks a full set.
        let hvc1 = present == 7;
        if hvc1 {
            for header in array_headers {
                data[header] |= 0x80;
            }
        }
        let space = match private[1] >> 6 {
            1 => "A",
            2 => "B",
            3 => "C",
            _ => "",
        };
        let profile = private[1] & 0x1f;
        let tier = if private[1] & 0x20 == 0 { 'L' } else { 'H' };
        let compatibility = u32::from_be_bytes(private[2..6].try_into().unwrap()).reverse_bits();
        let mut codec_string = format!(
            "{}.{}{}.{:X}.{}{}",
            if hvc1 { "hvc1" } else { "hev1" },
            space,
            profile,
            compatibility,
            tier,
            private[12]
        );
        let constraints = &private[6..12];
        if let Some(last) = constraints.iter().rposition(|&byte| byte != 0) {
            for byte in &constraints[..=last] {
                codec_string.push_str(&format!(".{:02X}", byte));
            }
        }
        Ok(Self {
            data,
            codec_string,
            nal_length_size,
            hvc1,
            parameter_sets,
        })
    }

    fn sample_entry(&self) -> &'static [u8; 4] {
        if self.hvc1 {
            b"hvc1"
        } else {
            b"hev1"
        }
    }

    fn package_sample(&self, sample: &[u8]) -> Result<Vec<u8>, String> {
        let mut output = Vec::with_capacity(sample.len());
        let mut offset = 0;
        while offset < sample.len() {
            let start = offset;
            if sample.len() - offset < self.nal_length_size {
                return Err("Truncated HEVC NAL length".into());
            }
            let mut length = 0usize;
            for &byte in &sample[offset..offset + self.nal_length_size] {
                length = (length << 8) | byte as usize;
            }
            offset += self.nal_length_size;
            if length < 2 || length > sample.len() - offset {
                return Err("Invalid HEVC sample NAL length".into());
            }
            let nal = &sample[offset..offset + length];
            let nal_type = (nal[0] >> 1) & 0x3f;
            offset += length;
            if self.hvc1 && (32..=34).contains(&nal_type) {
                if !self.parameter_sets.iter().any(|parameter| parameter == nal) {
                    return Err("HEVC parameter sets changed during hvc1 playback; reload with a consistent video configuration".into());
                }
            } else {
                output.extend_from_slice(&sample[start..offset]);
            }
        }
        Ok(output)
    }
}

fn codec_delay_ns(codec: &str, private: &[u8], declared: Option<u64>) -> u64 {
    declared.unwrap_or_else(|| {
        if codec == "A_OPUS" && private.len() >= 12 && private.starts_with(b"OpusHead") {
            (u16::from_le_bytes([private[10], private[11]]) as u64 * 1_000_000_000 + 24_000)
                / 48_000
        } else {
            0
        }
    })
}

fn audio_parameters(codec: &str, private: &[u8], rate: u32, channels: u16) -> (u32, u16) {
    if codec == "A_OPUS" && private.len() >= 19 && private.starts_with(b"OpusHead") {
        (48_000, private[9] as u16)
    } else if codec == "A_FLAC" {
        if let Some(metadata) = flac_metadata(private) {
            let info = &metadata[4..38];
            (
                ((info[10] as u32) << 12) | ((info[11] as u32) << 4) | ((info[12] as u32) >> 4),
                ((info[12] >> 1) & 7) as u16 + 1,
            )
        } else {
            (rate, channels)
        }
    } else {
        (rate, channels)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeAudioFormat {
    Aac,
    Opus,
    Flac,
}

// Browser support is queried in JS; this only describes formats this MP4 writer can package.
fn native_audio_format(codec: &str, private: &[u8]) -> Option<NativeAudioFormat> {
    match codec {
        codec if (codec == "A_AAC" || codec.starts_with("A_AAC/")) && private.len() >= 2 => {
            Some(NativeAudioFormat::Aac)
        }
        "A_OPUS"
            if private.len() >= 19
                && &private[..8] == b"OpusHead"
                && private[8] == 1
                && private[9] > 0
                && (if private[18] == 0 {
                    private[9] <= 2
                } else {
                    private.len() >= 21 + private[9] as usize && private[19] > 0
                }) =>
        {
            Some(NativeAudioFormat::Opus)
        }
        "A_FLAC" if flac_metadata(private).is_some() => Some(NativeAudioFormat::Flac),
        _ => None,
    }
}

fn flac_metadata(private: &[u8]) -> Option<&[u8]> {
    if private.len() < 42 || !private.starts_with(b"fLaC") {
        return None;
    }
    let metadata = &private[4..];
    if metadata[0] & 0x7f != 0 || metadata[1..4] != [0, 0, 34] {
        return None;
    }
    let stream_info = &metadata[4..38];
    let sample_rate = ((stream_info[10] as u32) << 12)
        | ((stream_info[11] as u32) << 4)
        | ((stream_info[12] as u32) >> 4);
    if sample_rate == 0 {
        return None;
    }
    let mut pos = 0usize;
    loop {
        if pos + 4 > metadata.len() {
            return None;
        }
        let size = ((metadata[pos + 1] as usize) << 16)
            | ((metadata[pos + 2] as usize) << 8)
            | metadata[pos + 3] as usize;
        let last = metadata[pos] & 0x80 != 0;
        pos = pos.checked_add(4 + size)?;
        if pos > metadata.len() {
            return None;
        }
        if last {
            return (pos == metadata.len()).then_some(metadata);
        }
    }
}

fn opus_packet_samples(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let frame_samples = if config < 12 {
        [480, 960, 1920, 2880][(config & 3) as usize]
    } else if config < 16 {
        [480, 960][(config & 1) as usize]
    } else {
        [120, 240, 480, 960][(config & 3) as usize]
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => (packet.get(1)? & 0x3f) as u32,
    };
    let samples = frame_samples * frames;
    (samples > 0 && samples <= 5760).then_some(samples)
}

fn flac_frame_samples(frame: &[u8]) -> Option<u32> {
    if frame.len() < 6 || frame[0] != 0xff || frame[1] & 0xfe != 0xf8 {
        return None;
    }
    let code = frame[2] >> 4;
    let number = frame[4];
    let number_len = if number & 0x80 == 0 {
        1
    } else {
        number.leading_ones() as usize
    };
    if number_len == 0 || number_len > 7 {
        return None;
    }
    let extra = 4 + number_len;
    match code {
        1 => Some(192),
        2..=5 => Some(576u32 << (code - 2)),
        6 => Some(*frame.get(extra)? as u32 + 1),
        7 => Some(u16::from_be_bytes([*frame.get(extra)?, *frame.get(extra + 1)?]) as u32 + 1),
        8..=15 => Some(256u32 << (code - 8)),
        _ => None,
    }
}

#[derive(Serialize)]
pub struct MkvHeader {
    pub duration: f64,
    pub tracks: Vec<MkvTrackInfo>,
    pub cues_position: Option<u64>,
    pub timestamp_scale: u64,
}

#[derive(Serialize)]
pub struct CuePoint {
    pub time: f64,
    pub offset: u64,
}

#[derive(Serialize)]
pub struct SubtitleCue {
    pub track_id: u64,
    pub start_ms: u64,
    pub duration_ms: u64,
    pub text: String,
}

// --- NEW ZERO-COPY MEMORY ALLOCATORS ---

#[no_mangle]
pub extern "C" fn alloc_memory(size: usize) -> *mut u8 {
    let mut buf = vec![0u8; size];
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

// Free memory created by alloc_memory
#[no_mangle]
pub extern "C" fn free_memory(ptr: *mut u8, size: usize) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        // We tell Rust the length was 0, but the capacity was `size`.
        let _buf = Vec::from_raw_parts(ptr, 0, size);
    }
}

// Free the MP4 segments returned by the Demuxer
#[no_mangle]
pub extern "C" fn free_segment(ptr: *mut u8, size: usize) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        // Safely reconstruct the boxed slice and let it drop instantly
        let _ = Box::from_raw(std::slice::from_raw_parts_mut(ptr, size));
    }
}

#[no_mangle]
pub extern "C" fn get_mkv_info_fast_json(ptr: *const u8, len: usize) -> *mut c_char {
    //println!("🦀 [Rust] Parsing started. Buffer size: {}", len);
    let mkv_data = unsafe { std::slice::from_raw_parts(ptr, len) };
    let iterator = WebmIterator::new(mkv_data, &[]);
    let mut tracks: Vec<MkvTrackInfo> = Vec::new();

    let mut timecode_scale = 1_000_000u64;
    let mut duration_raw = 0.0;
    let mut cues_pos: Option<u64> = None;

    let mut in_seek = false;
    let mut current_seek_id = Vec::new();

    let mut t_num = 0;
    let mut t_type = String::new();
    let mut t_name = String::new();
    let mut t_codec = String::new();
    let mut t_dur = 0;
    let mut t_width = 0;
    let mut t_height = 0;
    let mut t_private = Vec::new();
    let mut t_lang = String::from("eng");
    let mut t_sample_rate = 48000.0;
    let mut t_channels = 2;
    let mut t_delay = None;
    let mut t_preroll = 0;

    let get_codec_string = |codec: &str, private_data: &[u8]| -> String {
        if codec == "V_MPEG4/ISO/AVC" {
            if private_data.len() >= 4 {
                format!(
                    "avc1.{:02x}{:02x}{:02x}",
                    private_data[1], private_data[2], private_data[3]
                )
            } else {
                "avc1.4d401e".to_string()
            }
        } else if codec == "V_MPEGH/ISO/HEVC" {
            HevcConfig::parse(private_data)
                .map(|config| config.codec_string)
                .unwrap_or_else(|_| "unknown".into())
        } else if codec == "A_AAC" || codec.starts_with("A_AAC/") {
            if private_data.len() >= 2 {
                let object_type = (private_data[0] & 0xF8) >> 3;
                format!("mp4a.40.{}", object_type)
            } else {
                "mp4a.40.2".to_string()
            }
        }
        // --- AUDIO CODECS ---
        else if codec == "A_AC3" {
            "ac-3".to_string()
        } else if codec == "A_EAC3" {
            "ec-3".to_string()
        } else if codec == "A_TRUEHD" {
            "truehd".to_string()
        } else if codec == "A_DTS" {
            // Decoded by FFmpeg's dca decoder, then encoded to AAC in JS.
            "dts".to_string()
        } else if codec == "A_FLAC" {
            "flac".to_string()
        } else if codec == "A_OPUS" {
            "opus".to_string()
        } else {
            "unknown".to_string()
        }
    };

    for element in iterator {
        if let Ok(MatroskaSpec::Cluster(_)) = element {
            break;
        }
        match element {
            Ok(MatroskaSpec::TimestampScale(scale)) => timecode_scale = scale,
            Ok(MatroskaSpec::Duration(dur)) => duration_raw = dur,
            Ok(MatroskaSpec::Seek(_)) => {
                in_seek = true;
                current_seek_id.clear();
            }
            Ok(MatroskaSpec::SeekID(id)) => {
                if in_seek {
                    current_seek_id = id;
                }
            }
            Ok(MatroskaSpec::SeekPosition(pos)) => {
                if in_seek && current_seek_id == vec![0x1C, 0x53, 0xBB, 0x6B] {
                    cues_pos = Some(pos);
                }
            }
            Ok(MatroskaSpec::Name(name)) => t_name = name,
            Ok(MatroskaSpec::TrackEntry(_)) => {
                //println!("🦀 [Rust] Saving Track: {} ({})", t_num, t_codec);
                if t_num > 0 {
                    let final_codec = get_codec_string(&t_codec, &t_private);
                    tracks.push(MkvTrackInfo {
                        track_number: t_num,
                        track_type: t_type.clone(),
                        name: t_name.clone(),
                        codec_id: t_codec.clone(),
                        default_duration: t_dur,
                        codec_string: final_codec,
                        width: t_width,
                        height: t_height,
                        language: t_lang,
                        sample_rate: t_sample_rate,
                        channels: t_channels,
                        codec_private: t_private.clone(),
                        native_mp4: native_audio_format(&t_codec, &t_private).is_some(),
                        codec_delay_ns: codec_delay_ns(&t_codec, &t_private, t_delay),
                        seek_pre_roll_ns: t_preroll,
                    });
                }
                t_num = 0;
                t_type = "unknown".into();
                t_name = String::new();
                t_codec = "unknown".into();
                t_dur = 0;
                t_width = 0;
                t_height = 0;
                t_private.clear();
                t_lang = "eng".into();
                t_sample_rate = 48000.0;
                t_channels = 2;
                t_delay = None;
                t_preroll = 0;
            }
            Ok(MatroskaSpec::TrackNumber(num)) => {
                //println!("🦀 [Rust] Found TrackNumber: {}", num);
                t_num = num;
            }
            Ok(MatroskaSpec::TrackType(t)) => {
                //println!("🦀 [Rust] Found TrackType: {}", t);
                t_type = if t == 1 {
                    "video".into()
                } else if t == 2 {
                    "audio".into()
                } else if t == 17 {
                    "subtitle".into()
                } else {
                    "other".into()
                }
            }
            Ok(MatroskaSpec::CodecID(id)) => {
                //println!("🦀 [Rust] Found CodecID: {}", id);
                t_codec = id;
            }
            Ok(MatroskaSpec::CodecPrivate(data)) => {
                //println!("🦀 [Rust] Found CodecPrivate (Size: {} bytes)", data.len());
                t_private = data;
            }
            Err(e) => {
                // 🛑 THIS WILL CATCH THE SILENT CRASH
                println!("🦀 [Rust] FATAL PARSER ERROR: {:?}", e);
                break;
            }
            Ok(MatroskaSpec::DefaultDuration(d)) => t_dur = d,
            Ok(MatroskaSpec::PixelWidth(w)) => t_width = w,
            Ok(MatroskaSpec::PixelHeight(h)) => t_height = h,
            Ok(MatroskaSpec::Language(lang)) => t_lang = lang,
            Ok(MatroskaSpec::SamplingFrequency(freq)) => t_sample_rate = freq,
            Ok(MatroskaSpec::Channels(ch)) => t_channels = ch,
            Ok(MatroskaSpec::CodecDelay(delay)) => t_delay = Some(delay),
            Ok(MatroskaSpec::SeekPreRoll(preroll)) => t_preroll = preroll,
            _ => {}
        }
    }
    //println!("🦀 [Rust] Loop finished. Packaging JSON...");

    if t_num > 0 {
        let final_codec = get_codec_string(&t_codec, &t_private);
        let native_mp4 = native_audio_format(&t_codec, &t_private).is_some();
        let delay = codec_delay_ns(&t_codec, &t_private, t_delay);
        tracks.push(MkvTrackInfo {
            track_number: t_num,
            track_type: t_type,
            name: t_name,
            codec_id: t_codec,
            default_duration: t_dur,
            codec_string: final_codec,
            width: t_width,
            height: t_height,
            language: t_lang,
            sample_rate: t_sample_rate,
            channels: t_channels,
            native_mp4,
            codec_private: t_private,
            codec_delay_ns: delay,
            seek_pre_roll_ns: t_preroll,
        });
    }

    for track in &mut tracks {
        let (rate, channels) = audio_parameters(
            &track.codec_id,
            &track.codec_private,
            track.sample_rate as u32,
            track.channels as u16,
        );
        track.sample_rate = rate as f64;
        track.channels = channels as u64;
    }

    let final_duration = (duration_raw * timecode_scale as f64) / 1_000_000_000.0;
    let header = MkvHeader {
        duration: final_duration,
        tracks,
        cues_position: cues_pos,
        timestamp_scale: timecode_scale,
    };

    let json_string = serde_json::to_string(&header).unwrap_or_else(|_| "{}".to_string());

    let safe_json = json_string.replace('\0', "");
    let c_str = CString::new(safe_json).unwrap_or_else(|_| CString::new("{}").unwrap());
    c_str.into_raw()
}

#[no_mangle]
pub extern "C" fn free_string(s: *mut c_char) {
    unsafe {
        if s.is_null() {
            return;
        }
        let _ = CString::from_raw(s);
    }
}

#[no_mangle]
pub extern "C" fn parse_cues_json(ptr: *const u8, len: usize) -> *mut std::os::raw::c_char {
    let cues_data = unsafe { std::slice::from_raw_parts(ptr, len) };

    let mut start_offset = 0;
    if cues_data.len() > 4 {
        for i in 0..cues_data.len() - 4 {
            if cues_data[i] == 0x1C
                && cues_data[i + 1] == 0x53
                && cues_data[i + 2] == 0xBB
                && cues_data[i + 3] == 0x6B
            {
                start_offset = i;
                break;
            }
        }
    }

    let iterator = WebmIterator::new(&cues_data[start_offset..], &[]);
    let mut cue_points: Vec<CuePoint> = Vec::new();
    let mut current_time = 0.0;

    for element in iterator {
        if let Ok(MatroskaSpec::Cluster(_)) = element {
            break;
        }

        match element {
            Ok(MatroskaSpec::CueTime(t)) => current_time = t as f64,
            Ok(MatroskaSpec::CueClusterPosition(pos)) => {
                cue_points.push(CuePoint {
                    time: current_time / 1000.0,
                    offset: pos,
                });
            }
            Err(_) => break,
            _ => {}
        }
    }

    let json_string = serde_json::to_string(&cue_points).unwrap_or_else(|_| "[]".to_string());

    let safe_json = json_string.replace('\0', "");
    let c_str = CString::new(safe_json).unwrap_or_else(|_| CString::new("[]").unwrap());

    c_str.into_raw()
}

struct Frame {
    data: Vec<u8>,
    is_keyframe: bool,
    size: u32,
    dts: u64,
    duration: u32,
    ctts: i32,
}

struct AudioPacket {
    frame: Frame,
    trim_start: u32,
    trim_end: u32,
}

#[derive(Default)]
struct PendingBlockGroup<'a> {
    block: Option<&'a [u8]>,
    duration: Option<u64>,
    has_reference: bool,
    discard_padding: Option<i64>,
}

struct EbmlHeader {
    id: u64,
    size: Option<usize>,
    header_len: usize,
}

fn read_ebml_header(data: &[u8]) -> Result<Option<EbmlHeader>, String> {
    if data.is_empty() {
        return Ok(None);
    }
    let id_len = data[0].leading_zeros() as usize + 1;
    if id_len > 4 {
        return Err("Invalid EBML element ID".into());
    }
    if data.len() <= id_len {
        return Ok(None);
    }
    let mut id = 0u64;
    for &byte in &data[..id_len] {
        id = (id << 8) | byte as u64;
    }

    let size_len = data[id_len].leading_zeros() as usize + 1;
    if size_len > 8 {
        return Err("Invalid EBML element size".into());
    }
    let header_len = id_len + size_len;
    if data.len() < header_len {
        return Ok(None);
    }
    let mut size = (data[id_len] as u64) & (0xFFu64 >> size_len);
    for &byte in &data[id_len + 1..header_len] {
        size = (size << 8) | byte as u64;
    }
    let unknown_marker = (1u64 << (7 * size_len)) - 1;
    let size = if size == unknown_marker {
        None
    } else {
        Some(usize::try_from(size).map_err(|_| "EBML element size exceeds address space")?)
    };
    Ok(Some(EbmlHeader {
        id,
        size,
        header_len,
    }))
}

fn read_ebml_uint(data: &[u8]) -> Result<u64, String> {
    if data.len() > 8 {
        return Err("EBML unsigned integer exceeds eight bytes".into());
    }
    Ok(data
        .iter()
        .fold(0u64, |value, &byte| (value << 8) | byte as u64))
}

fn read_ebml_int(data: &[u8]) -> Result<i64, String> {
    if data.len() > 8 {
        return Err("EBML signed integer exceeds eight bytes".into());
    }
    let sign = data.first().is_some_and(|byte| byte & 0x80 != 0);
    let mut bytes = [if sign { 0xFF } else { 0 }; 8];
    bytes[8 - data.len()..].copy_from_slice(data);
    Ok(i64::from_be_bytes(bytes))
}

fn is_segment_child(id: u64) -> bool {
    matches!(
        id,
        0x114D9B74 // SeekHead
            | 0x1549A966 // Info
            | 0x1654AE6B // Tracks
            | 0x1F43B675 // Cluster
            | 0x1C53BB6B // Cues
            | 0x1941A469 // Attachments
            | 0x1043A770 // Chapters
            | 0x1254C367 // Tags
    )
}

struct MfraEntry {
    time: u64,
    offset: u64,
}

pub struct Demuxer {
    buffer: Vec<u8>,
    parse_offset: usize,
    cluster_open: bool,
    cluster_remaining: Option<usize>,
    parse_failed: bool,
    timestamp_scale: u64,
    audio_delay_samples: u64,
    audio_priming_remaining: u64,
    audio_seek_preroll_ns: u64,
    audio_roll_history: VecDeque<u32>,
    encoded_audio_next_dts: Option<u64>,
    video_track_id: u64,
    audio_track_id: u64,
    pub subtitle_tracks: Vec<u64>,
    codec_id: String,
    pub audio_codec_id: String,
    pub needs_transcode: bool,
    width: u16,
    height: u16,
    codec_private: Vec<u8>,
    hevc_config: Option<HevcConfig>,
    audio_private: Vec<u8>,
    audio_sample_rate: u32,
    audio_channels: u16,
    target_audio_channels: u16,
    initialized: bool,
    seq_number: u32,
    base_decode_time: u64,
    audio_base_decode_time: u64,
    frame_duration: u64,
    staged_video_frames: Vec<Frame>,
    staged_audio_frames: Vec<Frame>,
    staged_media_bytes: usize,
    pub staged_subtitles: Vec<SubtitleCue>,
    raw_audio_queue: VecDeque<AudioPacket>,
    last_audio_dts: u64,
    last_segment_len: usize,
    last_error: Option<CString>,
    current_cluster_time: u64,

    output_audio_format: NativeAudioFormat,
    output_audio_sample_rate: u32,
    output_opus_head: Vec<u8>,
    output_opus_pre_skip: u16,
    video_needs_keyframe: bool,
    video_seek_min_pts: Option<u64>,
    post_seek_video_frames: u8,

    mfra_ledger: Vec<MfraEntry>,
    absolute_file_offset: u64,
    init_segment_len: u64,
}

impl Demuxer {
    pub fn new(
        video_track_id: u64,
        audio_track_id: u64,
        width: u16,
        height: u16,
        _duration_ms: f64,
        codec_id: String,
    ) -> Demuxer {
        Demuxer {
            buffer: Vec::new(),
            parse_offset: 0,
            cluster_open: false,
            cluster_remaining: None,
            parse_failed: false,
            timestamp_scale: 1_000_000,
            audio_delay_samples: 0,
            audio_priming_remaining: 0,
            audio_seek_preroll_ns: 0,
            audio_roll_history: VecDeque::new(),
            encoded_audio_next_dts: None,
            video_track_id,
            audio_track_id,
            subtitle_tracks: Vec::new(),
            codec_id,
            audio_codec_id: String::new(),
            needs_transcode: true,
            width,
            height,
            codec_private: Vec::new(),
            hevc_config: None,
            audio_private: Vec::new(),
            audio_sample_rate: 48000,
            audio_channels: 2,
            target_audio_channels: 0,
            initialized: false,
            seq_number: 1,
            base_decode_time: 0,
            audio_base_decode_time: 0,
            frame_duration: 3753,
            staged_video_frames: Vec::new(),
            staged_audio_frames: Vec::new(),
            staged_media_bytes: 0,
            staged_subtitles: Vec::new(),
            raw_audio_queue: VecDeque::new(),
            last_audio_dts: 0,
            last_segment_len: 0,
            last_error: None,
            current_cluster_time: 0,
            output_audio_format: NativeAudioFormat::Aac,
            output_audio_sample_rate: 0,
            output_opus_head: Vec::new(),
            output_opus_pre_skip: 0,
            video_needs_keyframe: false,
            video_seek_min_pts: None,
            post_seek_video_frames: 0,
            mfra_ledger: Vec::new(),
            absolute_file_offset: 0,
            init_segment_len: 0,
        }
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.parse_offset = 0;
        self.cluster_open = false;
        self.cluster_remaining = None;
        self.parse_failed = false;
        self.last_error = None;
        self.audio_priming_remaining = self.audio_delay_samples;
        self.audio_roll_history.clear();
        self.encoded_audio_next_dts = None;
        if self.needs_transcode {
            unsafe {
                reset_audio();
            }
        }
        self.staged_video_frames.clear();
        self.staged_audio_frames.clear();
        self.staged_media_bytes = 0;
        self.staged_subtitles.clear();
        self.raw_audio_queue.clear();

        self.base_decode_time = 0;
        self.audio_base_decode_time = 0;

        self.mfra_ledger.clear();

        self.absolute_file_offset = self.init_segment_len;

        self.seq_number = 1;
        self.current_cluster_time = 0;
        self.video_needs_keyframe = true;
        self.video_seek_min_pts = None;
        self.post_seek_video_frames = 0;
    }

    fn effective_audio_format(&self) -> Option<NativeAudioFormat> {
        if self.needs_transcode {
            Some(self.output_audio_format)
        } else {
            native_audio_format(&self.audio_codec_id, &self.audio_private)
        }
    }

    fn is_opus_output(&self) -> bool {
        self.effective_audio_format() == Some(NativeAudioFormat::Opus)
    }

    fn effective_audio_sample_rate(&self) -> u32 {
        if self.needs_transcode {
            if self.output_audio_format == NativeAudioFormat::Opus {
                48_000
            } else if self.output_audio_sample_rate > 0 {
                self.output_audio_sample_rate
            } else {
                self.audio_sample_rate
            }
        } else {
            self.audio_sample_rate
        }
    }

    fn active_opus_head(&self) -> &[u8] {
        if self.needs_transcode {
            &self.output_opus_head
        } else {
            &self.audio_private
        }
    }

    fn opus_preroll_samples(&self) -> u64 {
        let preroll_ns = if self.needs_transcode {
            80_000_000
        } else {
            self.audio_seek_preroll_ns.max(80_000_000)
        };
        (preroll_ns as u128 * 48_000).div_ceil(1_000_000_000) as u64
    }

    pub fn init(&mut self, chunk: &[u8]) -> Result<Vec<u8>, String> {
        #[derive(Default)]
        struct PendingTrack {
            num: u64,
            dur_ns: u64,
            codec: Option<String>,
            private: Option<Vec<u8>>,
            sample_rate: Option<u32>,
            channels: Option<u16>,
            delay: Option<u64>,
            preroll: Option<u64>,
        }

        fn commit_track(track: PendingTrack, demuxer: &mut Demuxer, audio_delay: &mut Option<u64>) {
            if track.num == demuxer.video_track_id {
                if track.dur_ns > 0 {
                    demuxer.frame_duration = (track.dur_ns * 90000) / 1_000_000_000;
                }
                if let Some(private) = track.private {
                    demuxer.codec_private = private;
                }
            } else if track.num == demuxer.audio_track_id {
                if let Some(codec) = track.codec {
                    demuxer.audio_codec_id = codec;
                }
                if let Some(private) = track.private {
                    demuxer.audio_private = private;
                }
                if let Some(rate) = track.sample_rate {
                    demuxer.audio_sample_rate = rate;
                }
                if let Some(ch) = track.channels {
                    demuxer.audio_channels = ch;
                }
                if let Some(delay) = track.delay {
                    *audio_delay = Some(delay);
                }
                if let Some(preroll) = track.preroll {
                    demuxer.audio_seek_preroll_ns = preroll;
                }
            }
        }

        self.buffer.extend_from_slice(chunk);
        let header_bytes = std::mem::take(&mut self.buffer);
        let iterator = WebmIterator::new(&header_bytes[..], &[]);
        let mut current = PendingTrack::default();
        let mut audio_delay = None;

        for element in iterator {
            if let Ok(MatroskaSpec::Cluster(_)) = element {
                break;
            }
            match element {
                Ok(MatroskaSpec::TimestampScale(scale)) => self.timestamp_scale = scale,
                Ok(MatroskaSpec::TrackEntry(_)) => {
                    commit_track(std::mem::take(&mut current), self, &mut audio_delay);
                }
                Ok(MatroskaSpec::TrackNumber(num)) => current.num = num,
                Ok(MatroskaSpec::CodecID(id)) => current.codec = Some(id),
                Ok(MatroskaSpec::CodecPrivate(data)) => current.private = Some(data),
                Ok(MatroskaSpec::DefaultDuration(d)) => current.dur_ns = d,
                Ok(MatroskaSpec::SamplingFrequency(freq)) => {
                    current.sample_rate = Some(freq as u32)
                }
                Ok(MatroskaSpec::Channels(ch)) => current.channels = Some(ch as u16),
                Ok(MatroskaSpec::CodecDelay(delay)) => current.delay = Some(delay),
                Ok(MatroskaSpec::SeekPreRoll(preroll)) => current.preroll = Some(preroll),
                _ => {}
            }
        }

        drop(header_bytes);
        commit_track(current, self, &mut audio_delay);

        self.hevc_config = if self.codec_id == "V_MPEGH/ISO/HEVC" {
            Some(HevcConfig::parse(&self.codec_private)?)
        } else {
            None
        };

        // Use codec headers for the actual decoded clock in BOTH routes. Opus
        // always decodes at 48 kHz; FLAC's STREAMINFO is authoritative.
        (self.audio_sample_rate, self.audio_channels) = audio_parameters(
            &self.audio_codec_id,
            &self.audio_private,
            self.audio_sample_rate,
            self.audio_channels,
        );
        let delay_ns = codec_delay_ns(&self.audio_codec_id, &self.audio_private, audio_delay);
        self.audio_delay_samples = ((delay_ns as u128 * self.audio_sample_rate as u128
            + 500_000_000)
            / 1_000_000_000) as u64;
        self.audio_priming_remaining = self.audio_delay_samples;

        // Start the C decoder
        if self.audio_track_id > 0 && self.needs_transcode {
            let private_ptr = if self.audio_private.is_empty() {
                std::ptr::null()
            } else {
                self.audio_private.as_ptr()
            };
            let private_len = self.audio_private.len() as i32;

            // Pass the Matroska codec name; only C interprets FFmpeg enums.
            // The old E-AC-3 numeric value (86057) actually identified SIPR.
            let codec_name = CString::new(self.audio_codec_id.as_str())
                .map_err(|_| "Invalid audio codec name".to_string())?;

            let mut target_channels = if self.target_audio_channels > 0 {
                self.target_audio_channels
            } else {
                self.audio_channels
            };

            if target_channels > 6 {
                target_channels = 6;
            }

            let out_sample_rate = self.effective_audio_sample_rate();
            let result = unsafe {
                init_audio(
                    codec_name.as_ptr(),
                    out_sample_rate as i32,
                    target_channels as i32,
                    self.audio_channels as i32,
                    private_ptr,
                    private_len,
                )
            };
            if result < 0 {
                let detail_ptr = unsafe { audio_error_message(result) };
                let detail = if detail_ptr.is_null() {
                    "Unknown FFmpeg error".into()
                } else {
                    unsafe { CStr::from_ptr(detail_ptr) }
                        .to_string_lossy()
                        .into_owned()
                };
                return Err(format!(
                    "Audio decoder initialization failed for {}: {} (code {}, {} Hz, source channels {}, output channels {})",
                    self.audio_codec_id, detail, result, self.audio_sample_rate,
                    self.audio_channels, target_channels
                ));
            }

            // FIX 2: Save the downmixed channels so the MP4 headers match!
            self.audio_channels = target_channels;
        }

        if self.audio_track_id > 0
            && self.needs_transcode
            && self.output_audio_format == NativeAudioFormat::Opus
            && native_audio_format("A_OPUS", &self.output_opus_head).is_none()
        {
            return Err("Missing or invalid encoder OpusHead for transcoded Opus output".into());
        }

        if self.codec_private.is_empty() {
            if self.codec_id == "V_MPEG4/ISO/AVC" {
                // SYNTHESIZE FALLBACK: Build a generic H.264 profile
                // to appease the browser's MP4 strictness
                self.codec_private = vec![
                    0x01, // Version 1
                    0x42, // Profile (Baseline as safe fallback)
                    0x00, // Profile compatibility
                    0x1E, // Level (3.0)
                    0xFF, // 6 reserved bits + 2 bits NAL size length (11111111)
                    0xE0, // 3 reserved bits + 5 bits number of SPS (11100000 -> 0 SPS)
                    0x00, // Number of PPS (0 PPS)
                ];
            } else {
                return Err("No Video CodecPrivate found".into());
            }
        }
        if self.codec_id == "V_MPEG4/ISO/AVC"
            && self.codec_private.len() > 3
            && self.codec_private[1] == 0x53
        {
            self.codec_private[1] = 0x64;
        }

        if self.audio_track_id > 0
            && !self.needs_transcode
            && native_audio_format(&self.audio_codec_id, &self.audio_private).is_none()
        {
            return Err(format!(
                "Native MP4 muxing is unavailable for {}",
                self.audio_codec_id
            ));
        }
        if !self.needs_transcode {
            match native_audio_format(&self.audio_codec_id, &self.audio_private) {
                Some(NativeAudioFormat::Opus) => {
                    self.audio_sample_rate = 48000;
                    self.audio_channels = self.audio_private[9] as u16;
                }
                Some(NativeAudioFormat::Flac) => {
                    let stream_info = &flac_metadata(&self.audio_private).unwrap()[4..38];
                    self.audio_sample_rate = ((stream_info[10] as u32) << 12)
                        | ((stream_info[11] as u32) << 4)
                        | ((stream_info[12] as u32) >> 4);
                    self.audio_channels = ((stream_info[12] >> 1) & 7) as u16 + 1;
                }
                _ => {}
            }
        }

        self.initialized = true;
        self.buffer.clear();
        self.parse_offset = 0;
        self.cluster_open = false;
        self.cluster_remaining = None;
        self.parse_failed = false;
        self.last_error = None;

        let mut mp4 = Vec::new();
        let ftyp = start_box(&mut mp4, b"ftyp");
        mp4.extend_from_slice(b"isom");
        mp4.extend_from_slice(&512u32.to_be_bytes());
        mp4.extend_from_slice(b"isom");
        mp4.extend_from_slice(b"iso2");
        mp4.extend_from_slice(b"mp41");
        end_box(&mut mp4, ftyp);

        let moov = start_box(&mut mp4, b"moov");
        let mvhd = start_box(&mut mp4, b"mvhd");
        mp4.extend_from_slice(&[0; 12]);
        mp4.extend_from_slice(&1000u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&0x00010000u32.to_be_bytes()); // rate = 1.0
        mp4.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
        mp4.extend_from_slice(&[0; 10]); // reserved
        mp4.extend_from_slice(&[
            0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
        ]); // identity matrix (36 bytes)
        mp4.extend_from_slice(&[0; 24]); // pre_defined

        let next_track_id = if self.audio_track_id > 0 { 3u32 } else { 2u32 };
        mp4.extend_from_slice(&next_track_id.to_be_bytes());
        end_box(&mut mp4, mvhd);

        let mvex = start_box(&mut mp4, b"mvex");
        let trex_vid = start_box(&mut mp4, b"trex");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&1u32.to_be_bytes());
        mp4.extend_from_slice(&1u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, trex_vid);

        if self.audio_track_id > 0 {
            let trex_aud = start_box(&mut mp4, b"trex");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&2u32.to_be_bytes());
            mp4.extend_from_slice(&1u32.to_be_bytes());
            mp4.extend_from_slice(&0u32.to_be_bytes());
            mp4.extend_from_slice(&0u32.to_be_bytes());
            mp4.extend_from_slice(&0u32.to_be_bytes());
            end_box(&mut mp4, trex_aud);
        }
        end_box(&mut mp4, mvex);

        let trak = start_box(&mut mp4, b"trak");
        let tkhd = start_box(&mut mp4, b"tkhd");
        mp4.extend_from_slice(&[0, 0, 0, 3]);
        mp4.extend_from_slice(&[0; 8]);
        mp4.extend_from_slice(&1u32.to_be_bytes());
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&[0; 16]);
        mp4.extend_from_slice(&[
            0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
        ]);
        mp4.extend_from_slice(&((self.width as u32) << 16).to_be_bytes());
        mp4.extend_from_slice(&((self.height as u32) << 16).to_be_bytes());
        end_box(&mut mp4, tkhd);
        let mdia = start_box(&mut mp4, b"mdia");
        let mdhd = start_box(&mut mp4, b"mdhd");
        mp4.extend_from_slice(&[0; 12]);
        mp4.extend_from_slice(&90000u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&[0x15, 0xc7, 0, 0]);
        end_box(&mut mp4, mdhd);
        let hdlr = start_box(&mut mp4, b"hdlr");
        mp4.extend_from_slice(&[0; 8]);
        mp4.extend_from_slice(b"vide");
        mp4.extend_from_slice(&[0; 12]);
        mp4.extend_from_slice(b"VideoHandler\0");
        end_box(&mut mp4, hdlr);
        let minf = start_box(&mut mp4, b"minf");
        let vmhd = start_box(&mut mp4, b"vmhd");
        mp4.extend_from_slice(&[0, 0, 0, 1]);
        mp4.extend_from_slice(&[0; 8]);
        end_box(&mut mp4, vmhd);
        let dinf = start_box(&mut mp4, b"dinf");
        let dref = start_box(&mut mp4, b"dref");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&1u32.to_be_bytes());
        let url = start_box(&mut mp4, b"url ");
        mp4.extend_from_slice(&[0, 0, 0, 1]);
        end_box(&mut mp4, url);
        end_box(&mut mp4, dref);
        end_box(&mut mp4, dinf);
        let stbl = start_box(&mut mp4, b"stbl");
        let stsd = start_box(&mut mp4, b"stsd");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&1u32.to_be_bytes());

        let is_hevc = self.codec_id == "V_MPEGH/ISO/HEVC";
        let sample_entry_tag = self
            .hevc_config
            .as_ref()
            .map_or(b"avc1", HevcConfig::sample_entry);
        let config_box_tag = if is_hevc { b"hvcC" } else { b"avcC" };
        let config_data = self
            .hevc_config
            .as_ref()
            .map_or(self.codec_private.as_slice(), |config| {
                config.data.as_slice()
            });

        let sample_entry = start_box(&mut mp4, sample_entry_tag);
        mp4.extend_from_slice(&[0; 6]);
        mp4.extend_from_slice(&1u16.to_be_bytes());
        mp4.extend_from_slice(&[0; 16]);
        mp4.extend_from_slice(&self.width.to_be_bytes());
        mp4.extend_from_slice(&self.height.to_be_bytes());
        mp4.extend_from_slice(&[0x00, 0x48, 0x00, 0x00]);
        mp4.extend_from_slice(&[0x00, 0x48, 0x00, 0x00]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&1u16.to_be_bytes());
        mp4.extend_from_slice(&[0; 32]);
        mp4.extend_from_slice(&0x0018u16.to_be_bytes());
        mp4.extend_from_slice(&(-1i16).to_be_bytes());
        write_box_header(&mut mp4, config_box_tag, (8 + config_data.len()) as u32);
        mp4.extend_from_slice(config_data);
        end_box(&mut mp4, sample_entry);
        end_box(&mut mp4, stsd);

        let stts = start_box(&mut mp4, b"stts");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, stts);
        let ctts = start_box(&mut mp4, b"ctts");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, ctts);
        let stsz = start_box(&mut mp4, b"stsz");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, stsz);
        let stco = start_box(&mut mp4, b"stco");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, stco);
        let stsc = start_box(&mut mp4, b"stsc");
        mp4.extend_from_slice(&[0; 4]);
        mp4.extend_from_slice(&0u32.to_be_bytes());
        end_box(&mut mp4, stsc);
        end_box(&mut mp4, stbl);
        end_box(&mut mp4, minf);
        end_box(&mut mp4, mdia);
        end_box(&mut mp4, trak);

        if self.audio_track_id > 0 {
            let a_trak = start_box(&mut mp4, b"trak");
            let a_tkhd = start_box(&mut mp4, b"tkhd");
            mp4.extend_from_slice(&[0, 0, 0, 7]);
            mp4.extend_from_slice(&[0; 8]);
            mp4.extend_from_slice(&2u32.to_be_bytes());
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u32.to_be_bytes());
            mp4.extend_from_slice(&[0; 12]); // reserved(8) + layer(2) + alt_group(2); volume follows below
            mp4.extend_from_slice(&[
                0x01, 0x00, 0x00, 0x00, // volume = 1.0, reserved = 0
                0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00,
                0x00, // identity matrix (36 bytes)
                0, 0, 0, 0, 0, 0, 0, 0, // width = 0, height = 0 (8 bytes)
            ]);
            end_box(&mut mp4, a_tkhd);

            let elst_delay_samples = if self.needs_transcode {
                if self.is_opus_output() {
                    self.output_opus_pre_skip as u64
                } else {
                    0
                }
            } else {
                self.audio_delay_samples
            };

            if elst_delay_samples > 0 || self.is_opus_output() {
                let edts = start_box(&mut mp4, b"edts");
                let elst = start_box(&mut mp4, b"elst");
                mp4.extend_from_slice(&[1, 0, 0, 0]);
                mp4.extend_from_slice(&1u32.to_be_bytes());
                mp4.extend_from_slice(&0u64.to_be_bytes()); // implicit duration
                mp4.extend_from_slice(&elst_delay_samples.to_be_bytes());
                mp4.extend_from_slice(&[0, 1, 0, 0]); // media rate 1.0
                end_box(&mut mp4, elst);
                end_box(&mut mp4, edts);
            }

            let a_mdia = start_box(&mut mp4, b"mdia");
            let out_sample_rate = self.effective_audio_sample_rate();
            let a_mdhd = start_box(&mut mp4, b"mdhd");
            mp4.extend_from_slice(&[0; 12]);
            mp4.extend_from_slice(&out_sample_rate.to_be_bytes());
            mp4.extend_from_slice(&0u32.to_be_bytes());
            mp4.extend_from_slice(&[0x15, 0xc7, 0, 0]);
            end_box(&mut mp4, a_mdhd);

            let a_hdlr = start_box(&mut mp4, b"hdlr");
            mp4.extend_from_slice(&[0; 8]);
            mp4.extend_from_slice(b"soun");
            mp4.extend_from_slice(&[0; 12]);
            mp4.extend_from_slice(b"SoundHandler\0");
            end_box(&mut mp4, a_hdlr);

            let a_minf = start_box(&mut mp4, b"minf");
            let smhd = start_box(&mut mp4, b"smhd");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u16.to_be_bytes());
            mp4.extend_from_slice(&0u16.to_be_bytes());
            end_box(&mut mp4, smhd);
            let a_dinf = start_box(&mut mp4, b"dinf");
            let a_dref = start_box(&mut mp4, b"dref");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&1u32.to_be_bytes());
            let a_url = start_box(&mut mp4, b"url ");
            mp4.extend_from_slice(&[0, 0, 0, 1]);
            end_box(&mut mp4, a_url);
            end_box(&mut mp4, a_dref);
            end_box(&mut mp4, a_dinf);

            let a_stbl = start_box(&mut mp4, b"stbl");
            let a_stsd = start_box(&mut mp4, b"stsd");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&1u32.to_be_bytes());

            let audio_format = self.effective_audio_format().unwrap();
            let entry_tag: &[u8; 4] = match audio_format {
                NativeAudioFormat::Aac => b"mp4a",
                NativeAudioFormat::Opus => b"Opus",
                NativeAudioFormat::Flac => b"fLaC",
            };
            let audio_entry = start_box(&mut mp4, entry_tag);
            mp4.extend_from_slice(&[0; 6]);
            mp4.extend_from_slice(&1u16.to_be_bytes());
            mp4.extend_from_slice(&[0; 8]);
            let channel_count = if audio_format == NativeAudioFormat::Opus {
                let head = self.active_opus_head();
                if head[18] != 0 {
                    head[19] as u16 + head[20] as u16
                } else {
                    head[9] as u16
                }
            } else {
                self.audio_channels
            };
            mp4.extend_from_slice(&channel_count.to_be_bytes());

            let sample_size = if audio_format == NativeAudioFormat::Flac {
                let metadata = flac_metadata(&self.audio_private).unwrap();
                ((((metadata[16] & 1) as u16) << 4) | (metadata[17] >> 4) as u16) + 1
            } else {
                16
            };
            mp4.extend_from_slice(&sample_size.to_be_bytes());
            mp4.extend_from_slice(&0u16.to_be_bytes());
            mp4.extend_from_slice(&0u16.to_be_bytes());
            let mut entry_rate = out_sample_rate;
            while entry_rate > 65535 && entry_rate % 2 == 0 {
                entry_rate /= 2;
            }
            entry_rate = entry_rate.min(65535);
            mp4.extend_from_slice(&(entry_rate << 16).to_be_bytes());

            match audio_format {
                NativeAudioFormat::Opus => {
                    let head = self.active_opus_head();
                    let dops = start_box(&mut mp4, b"dOps");
                    mp4.extend_from_slice(&[0, head[9]]);
                    mp4.extend_from_slice(&u16::from_le_bytes([head[10], head[11]]).to_be_bytes());
                    mp4.extend_from_slice(
                        &u32::from_le_bytes([head[12], head[13], head[14], head[15]]).to_be_bytes(),
                    );
                    mp4.extend_from_slice(&i16::from_le_bytes([head[16], head[17]]).to_be_bytes());
                    mp4.push(head[18]);
                    if head[18] != 0 {
                        mp4.extend_from_slice(&head[19..21 + head[9] as usize]);
                    }
                    end_box(&mut mp4, dops);
                }
                NativeAudioFormat::Flac => {
                    let dfla = start_box(&mut mp4, b"dfLa");
                    mp4.extend_from_slice(&[0; 4]);
                    mp4.extend_from_slice(flac_metadata(&self.audio_private).unwrap());
                    end_box(&mut mp4, dfla);
                }
                NativeAudioFormat::Aac => {
                    let esds = start_box(&mut mp4, b"esds");
                    mp4.extend_from_slice(&[0; 4]);

                    //  AAC CONFIGURATOR
                    let mut dynamic_aac_config = vec![0x11, 0x90]; // Default 48k Stereo

                    if self.needs_transcode || self.audio_private.is_empty() {
                        let sr_idx = match self.audio_sample_rate {
                            96000 => 0,
                            88200 => 1,
                            64000 => 2,
                            48000 => 3,
                            44100 => 4,
                            32000 => 5,
                            24000 => 6,
                            22050 => 7,
                            16000 => 8,
                            12000 => 9,
                            11025 => 10,
                            8000 => 11,
                            7350 => 12,
                            _ => 3, // fallback to 48k
                        };

                        // AAC-LC Object Type is 2. (2 << 3 = 16)
                        let asc1 = 16 | (sr_idx >> 1);
                        let asc2 = ((sr_idx & 1) << 7) | ((self.audio_channels as u8) << 3);
                        dynamic_aac_config = vec![asc1, asc2];
                    }

                    let (private_bytes, private_len) =
                        if self.needs_transcode || self.audio_private.is_empty() {
                            (dynamic_aac_config.as_slice(), 2u8)
                        } else {
                            (
                                self.audio_private.as_slice(),
                                self.audio_private.len() as u8,
                            )
                        };

                    let dec_config_len = 13 + 2 + private_len;
                    let es_desc_len = 3 + 2 + dec_config_len + 3;

                    mp4.extend_from_slice(&[0x03, es_desc_len]);
                    mp4.extend_from_slice(&[0x00, 0x00, 0x00]);
                    mp4.extend_from_slice(&[0x04, dec_config_len]);
                    mp4.extend_from_slice(&[0x40, 0x15]);
                    mp4.extend_from_slice(&[0x00, 0x00, 0x00]);
                    mp4.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
                    mp4.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

                    mp4.extend_from_slice(&[0x05, private_len]);
                    mp4.extend_from_slice(private_bytes);

                    mp4.extend_from_slice(&[0x06, 0x01, 0x02]);
                    end_box(&mut mp4, esds);
                }
            }

            end_box(&mut mp4, audio_entry);
            end_box(&mut mp4, a_stsd);

            if audio_format == NativeAudioFormat::Opus {
                let distance =
                    -((self.opus_preroll_samples().div_ceil(120)).min(i16::MAX as u64) as i16);
                write_roll_groups(&mut mp4, &[distance], false);
            }

            let a_stts = start_box(&mut mp4, b"stts");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u32.to_be_bytes());
            end_box(&mut mp4, a_stts);
            let a_stsz = start_box(&mut mp4, b"stsz");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u32.to_be_bytes());
            mp4.extend_from_slice(&0u32.to_be_bytes());
            end_box(&mut mp4, a_stsz);
            let a_stco = start_box(&mut mp4, b"stco");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u32.to_be_bytes());
            end_box(&mut mp4, a_stco);
            let a_stsc = start_box(&mut mp4, b"stsc");
            mp4.extend_from_slice(&[0; 4]);
            mp4.extend_from_slice(&0u32.to_be_bytes());
            end_box(&mut mp4, a_stsc);

            end_box(&mut mp4, a_stbl);
            end_box(&mut mp4, a_minf);
            end_box(&mut mp4, a_mdia);
            end_box(&mut mp4, a_trak);
        }

        end_box(&mut mp4, moov);

        self.absolute_file_offset = mp4.len() as u64;
        self.init_segment_len = self.absolute_file_offset;

        self.video_needs_keyframe = true;
        self.video_seek_min_pts = None;
        self.post_seek_video_frames = 0;

        Ok(mp4)
    }

    fn stage_media_block(
        &mut self,
        block_data: &[u8],
        is_keyframe: bool,
        padding_ns: i64,
    ) -> Result<(), String> {
        let (track_id, header_len) = read_vint(block_data);
        if block_data.len() <= header_len + 3 {
            return Ok(());
        }

        let offset = header_len + 3;
        let rel_time = i16::from_be_bytes([block_data[header_len], block_data[header_len + 1]]);
        let abs_pts_ms_i64 = (self.current_cluster_time as i64 + rel_time as i64).max(0);
        let abs_pts_ms =
            ((abs_pts_ms_i64 as u128 * self.timestamp_scale as u128) / 1_000_000) as u64;

        if track_id == self.video_track_id {
            let pts = abs_pts_ms * 90;

            if self.video_needs_keyframe {
                if !is_keyframe {
                    return Ok(());
                }
                self.video_needs_keyframe = false;
                self.video_seek_min_pts = Some(pts);
                self.post_seek_video_frames = 0;
            } else if let Some(min_pts) = self.video_seek_min_pts {
                if is_keyframe || self.post_seek_video_frames >= 16 {
                    self.video_seek_min_pts = None;
                } else {
                    self.post_seek_video_frames += 1;
                    if pts < min_pts {
                        return Ok(());
                    }
                }
            }

            let data = match &self.hevc_config {
                Some(config) => config.package_sample(&block_data[offset..])?,
                None => block_data[offset..].to_vec(),
            };
            if data.is_empty() {
                return Ok(());
            }
            let size = data.len() as u32;
            let pts = abs_pts_ms * 90;
            if self.base_decode_time == 0 {
                self.base_decode_time = pts;
            }

            let dts = self.base_decode_time;
            self.base_decode_time += self.frame_duration;
            let ctts = (pts as i64 - dts as i64) as i32;
            self.staged_video_frames.push(Frame {
                size,
                data,
                is_keyframe,
                dts,
                duration: self.frame_duration as u32,
                ctts,
            });
            self.staged_media_bytes = self.staged_media_bytes.saturating_add(size as usize);
        } else if track_id == self.audio_track_id {
            let frames = parse_lacing(block_data, header_len);
            if frames.is_empty() {
                return Err("Invalid audio lacing".into());
            }
            let durations: Vec<u32> = frames
                .iter()
                .map(|data| match self.audio_codec_id.as_str() {
                    "A_AC3" | "A_EAC3" => Ok(1536),
                    "A_OPUS" => opus_packet_samples(data).ok_or("Invalid Opus packet duration"),
                    "A_DTS" => Ok(512),
                    "A_TRUEHD" => Ok(40),
                    "A_FLAC" => flac_frame_samples(data).ok_or("Invalid FLAC frame duration"),
                    _ => Ok(1024),
                })
                .collect::<Result<_, _>>()?;
            let padding = ((padding_ns.unsigned_abs() as u128 * self.audio_sample_rate as u128
                + 500_000_000)
                / 1_000_000_000) as u64;
            let total_samples: u64 = durations.iter().map(|&n| n as u64).sum();
            if padding > total_samples {
                return Err("DiscardPadding exceeds audio block duration".into());
            }
            // MP4 can express a shortened final Opus packet. Per-block leading
            // trim, fully discarded packets and padded FLAC need PCM trimming.
            if !self.needs_transcode
                && padding > 0
                && (padding_ns < 0
                    || self.audio_codec_id != "A_OPUS"
                    || padding >= *durations.last().unwrap() as u64)
            {
                return Err(
                    "Native audio trimming requires AAC conversion: unsupported DiscardPadding"
                        .into(),
                );
            }
            let block_dts = ((abs_pts_ms_i64 as u128
                * self.timestamp_scale as u128
                * self.audio_sample_rate as u128)
                / 1_000_000_000) as u64;
            let jitter = (self.timestamp_scale as u128 * self.audio_sample_rate as u128)
                .div_ceil(1_000_000_000) as u64
                + 1;
            if self.audio_base_decode_time == 0
                || block_dts.abs_diff(self.audio_base_decode_time) > jitter
            {
                self.audio_base_decode_time = block_dts;
            }
            let mut samples_before = 0u64;
            let leading_samples = self
                .audio_priming_remaining
                .min(total_samples)
                .saturating_add(if padding_ns < 0 { padding } else { 0 });
            for (frame_data, samples_per_frame) in frames.into_iter().zip(durations) {
                let dts = self.audio_base_decode_time;
                self.audio_base_decode_time += samples_per_frame as u64;
                let start_trim = leading_samples
                    .saturating_sub(samples_before)
                    .min(samples_per_frame as u64) as u32;
                samples_before += samples_per_frame as u64;
                let end_trim = if padding_ns > 0 {
                    padding
                        .saturating_sub(total_samples - samples_before)
                        .min(samples_per_frame as u64) as u32
                } else {
                    0
                };

                let mut frame = Frame {
                    size: frame_data.len() as u32,
                    data: frame_data.to_vec(),
                    is_keyframe: true,
                    dts,
                    duration: samples_per_frame,
                    ctts: 0,
                };
                if self.needs_transcode {
                    self.audio_priming_remaining = self
                        .audio_priming_remaining
                        .saturating_sub(samples_per_frame as u64);
                    let trim_start = start_trim;
                    let trim_end = end_trim.min(samples_per_frame - trim_start);
                    self.raw_audio_queue.push_back(AudioPacket {
                        frame,
                        trim_start,
                        trim_end,
                    });
                } else {
                    frame.duration -= end_trim;
                    self.staged_media_bytes =
                        self.staged_media_bytes.saturating_add(frame.data.len());
                    self.staged_audio_frames.push(frame);
                }
            }
            if padding_ns > 0 {
                self.audio_base_decode_time = self.audio_base_decode_time.saturating_sub(padding);
            }
        }
        Ok(())
    }

    fn finish_block_group(&mut self, group: PendingBlockGroup<'_>) -> Result<(), String> {
        let block_data = group.block.ok_or("BlockGroup has no Block")?;
        let (track_id, header_len) = read_vint(block_data);
        if header_len == 0 || block_data.len() <= header_len + 3 {
            return Err("Invalid BlockGroup Block header or empty payload".into());
        }
        if track_id != self.video_track_id
            && track_id != self.audio_track_id
            && !self.subtitle_tracks.contains(&track_id)
        {
            return Ok(());
        }
        if self.subtitle_tracks.contains(&track_id) {
            if let Some(duration) = group.duration {
                let rel_time =
                    i16::from_be_bytes([block_data[header_len], block_data[header_len + 1]]);
                let pts = (self.current_cluster_time as i64 + rel_time as i64).max(0);
                self.staged_subtitles.push(SubtitleCue {
                    track_id,
                    start_ms: ((pts as u128 * self.timestamp_scale as u128) / 1_000_000) as u64,
                    duration_ms: ((duration as u128 * self.timestamp_scale as u128) / 1_000_000)
                        as u64,
                    text: String::from_utf8_lossy(&block_data[header_len + 3..]).into_owned(),
                });
            }
        } else {
            self.stage_media_block(
                block_data,
                !group.has_reference,
                group.discard_padding.unwrap_or(0),
            )?;
        }
        Ok(())
    }

    fn process_block_group(&mut self, payload: &[u8]) -> Result<(), String> {
        let mut group = PendingBlockGroup::default();
        let mut cursor = 0;
        while cursor < payload.len() {
            let header =
                read_ebml_header(&payload[cursor..])?.ok_or("Truncated BlockGroup child header")?;
            let size = header.size.ok_or("Unknown-sized BlockGroup child")?;
            let data_start = cursor
                .checked_add(header.header_len)
                .ok_or("BlockGroup child size overflows address space")?;
            let end = data_start
                .checked_add(size)
                .ok_or("BlockGroup child size overflows address space")?;
            if end > payload.len() {
                return Err("BlockGroup child exceeds its parent".into());
            }
            let data = &payload[data_start..end];
            match header.id {
                0xA1 => group.block = Some(data),
                0x9B => group.duration = Some(read_ebml_uint(data)?),
                0xFB => {
                    read_ebml_int(data)?;
                    group.has_reference = true;
                }
                0x75A2 => group.discard_padding = Some(read_ebml_int(data)?),
                _ => {}
            }
            cursor = end;
        }
        self.finish_block_group(group)
    }

    fn process_cluster_child(&mut self, id: u64, data: &[u8]) -> Result<(), String> {
        match id {
            0xE7 => self.current_cluster_time = read_ebml_uint(data)?,
            0xA3 => {
                let (track_id, header_len) = read_vint(data);
                if header_len == 0 || data.len() <= header_len + 3 {
                    return Err("Invalid SimpleBlock header or empty payload".into());
                }
                if track_id != self.video_track_id && track_id != self.audio_track_id {
                    return Ok(());
                }
                let is_keyframe = data[header_len + 2] & 0x80 != 0;
                self.stage_media_block(data, is_keyframe, 0)?;
            }
            0xA0 => self.process_block_group(data)?,
            _ => {} // Other Cluster children are skipped by their declared EBML size.
        }
        Ok(())
    }

    fn parse_available(&mut self, input: &[u8], is_final: bool) -> Result<(), String> {
        loop {
            if !self.cluster_open {
                if self.parse_offset == input.len() {
                    return Ok(());
                }
                let available = &input[self.parse_offset..];
                let header = match read_ebml_header(available)? {
                    Some(header) => header,
                    None if is_final => return Err("Truncated EBML element header".into()),
                    None => return Ok(()),
                };
                if header.id != 0x1F43B675 {
                    if !is_segment_child(header.id) && !matches!(header.id, 0xEC | 0xBF) {
                        return Err(format!(
                            "Unexpected EBML element 0x{:X} before Cluster",
                            header.id
                        ));
                    }
                    let size = header.size.ok_or("Unknown-sized element before Cluster")?;
                    let end = header
                        .header_len
                        .checked_add(size)
                        .ok_or("EBML element size overflows address space")?;
                    if end > available.len() {
                        return if is_final {
                            Err("Truncated EBML element before Cluster".into())
                        } else {
                            Ok(())
                        };
                    }
                    self.parse_offset += end;
                    continue;
                }
                self.parse_offset += header.header_len;
                self.cluster_open = true;
                self.cluster_remaining = header.size;
                continue;
            }

            if self.cluster_remaining == Some(0) {
                self.cluster_open = false;
                self.cluster_remaining = None;
                continue;
            }
            if self.parse_offset == input.len() {
                if is_final {
                    if self.cluster_remaining.is_some() {
                        return Err("Truncated Cluster".into());
                    }
                    self.cluster_open = false;
                    continue;
                }
                return Ok(());
            }

            let available = &input[self.parse_offset..];
            let child = match read_ebml_header(available)? {
                Some(header) => header,
                None if is_final => return Err("Truncated Cluster child header".into()),
                None => return Ok(()),
            };
            if let Some(remaining) = self.cluster_remaining {
                if child.header_len > remaining {
                    return Err("Cluster child header exceeds its parent".into());
                }
            }
            if is_segment_child(child.id) {
                if self.cluster_remaining.is_some() {
                    return Err("Segment child starts inside a known-sized Cluster".into());
                }
                self.cluster_open = false;
                continue;
            }
            let size = child.size.ok_or("Unknown-sized nested Cluster child")?;
            let end = child
                .header_len
                .checked_add(size)
                .ok_or("Cluster child size overflows address space")?;
            if self
                .cluster_remaining
                .is_some_and(|remaining| end > remaining)
            {
                return Err("Cluster child exceeds its parent".into());
            }
            if end > available.len() {
                return if is_final {
                    Err("Truncated Cluster child".into())
                } else {
                    Ok(())
                };
            }
            if matches!(child.id, 0xE7 | 0xA3 | 0xA0) {
                let start = self.parse_offset + child.header_len;
                self.process_cluster_child(child.id, &input[start..self.parse_offset + end])?;
            }
            self.parse_offset += end;
            if let Some(remaining) = self.cluster_remaining.as_mut() {
                *remaining -= end;
            }
        }
    }

    pub fn parse_chunk(&mut self, chunk: &[u8], is_final: bool) -> usize {
        if !self.initialized || self.parse_failed {
            return 0;
        }
        let result = if self.buffer.is_empty() {
            // Most chunks contain complete elements. Parse their borrowed Wasm
            // input directly and retain only an incomplete trailing element.
            let result = self.parse_available(chunk, is_final);
            self.buffer.extend_from_slice(&chunk[self.parse_offset..]);
            result
        } else {
            // A child crossed the chunk boundary, so join its saved prefix with
            // this chunk before parsing. Move the Vec out to keep child slices
            // borrowed while staged frames are mutated.
            let mut input = std::mem::take(&mut self.buffer);
            input.extend_from_slice(chunk);
            let result = self.parse_available(&input, is_final);
            input.drain(..self.parse_offset);
            self.buffer = input;
            result
        };
        self.parse_offset = 0;
        if let Err(error) = result {
            self.last_error = CString::new(error).ok();
            self.parse_failed = true;
        }
        self.staged_video_frames.len()
    }

    pub fn should_emit_segment(
        &self,
        max_frames: usize,
        max_duration_ms: u32,
        max_bytes: usize,
    ) -> bool {
        // Decode timestamps and durations use each track's own timescale. Check
        // audio independently so sparse/absent video cannot hold audio forever.
        // Queue endpoints and a running byte count keep this query O(1).
        let duration_ms = |frames: &[Frame], timescale: u32| -> f64 {
            match (frames.first(), frames.last()) {
                (Some(first), Some(last)) if timescale > 0 => {
                    last.dts
                        .saturating_add(last.duration as u64)
                        .saturating_sub(first.dts) as f64
                        * 1000.0
                        / timescale as f64
                }
                _ => 0.0,
            }
        };
        (max_frames > 0 && self.staged_video_frames.len() >= max_frames)
            || (max_bytes > 0 && self.staged_media_bytes >= max_bytes)
            || (max_duration_ms > 0
                && (duration_ms(&self.staged_video_frames, 90_000) >= max_duration_ms as f64
                    || duration_ms(
                        &self.staged_audio_frames,
                        self.effective_audio_sample_rate(),
                    ) >= max_duration_ms as f64))
    }

    pub fn get_mp4_segment(&mut self) -> Vec<u8> {
        let video_frames = std::mem::take(&mut self.staged_video_frames);
        let audio_frames = std::mem::take(&mut self.staged_audio_frames);
        self.staged_media_bytes = 0;

        if video_frames.is_empty() && audio_frames.is_empty() {
            return Vec::new();
        }

        // Split audio at any forward DTS discontinuity so each run gets its own tfdt.
        let mut output = Vec::new();
        let mut run_start = 0;
        let mut first_fragment = true;

        loop {
            let mut run_end = audio_frames.len();
            if run_start < audio_frames.len() {
                for i in (run_start + 1)..audio_frames.len() {
                    let prev_end = audio_frames[i - 1]
                        .dts
                        .saturating_add(audio_frames[i - 1].duration as u64);
                    if audio_frames[i].dts != prev_end {
                        run_end = i;
                        break;
                    }
                }
            }

            let vid = if first_fragment {
                video_frames.as_slice()
            } else {
                &[]
            };
            let aud = if run_start < audio_frames.len() {
                &audio_frames[run_start..run_end]
            } else {
                &[]
            };
            output.extend_from_slice(&self.build_mp4_fragment(vid, aud));
            first_fragment = false;
            run_start = run_end;

            if run_start >= audio_frames.len() {
                break;
            }
        }

        output
    }

    fn build_mp4_fragment(&mut self, video_frames: &[Frame], audio_frames: &[Frame]) -> Vec<u8> {
        if video_frames.is_empty() && audio_frames.is_empty() {
            return Vec::new();
        }

        if !video_frames.is_empty() && video_frames[0].is_keyframe {
            self.mfra_ledger.push(MfraEntry {
                time: video_frames[0].dts,
                offset: self.absolute_file_offset,
            });
        }

        let mut moof = Vec::new();
        let header = start_box(&mut moof, b"moof");
        let mfhd = start_box(&mut moof, b"mfhd");
        moof.extend_from_slice(&[0; 4]);
        moof.extend_from_slice(&self.seq_number.to_be_bytes());
        end_box(&mut moof, mfhd);
        self.seq_number += 1;

        let mut video_offset_pos = 0;
        let mut audio_offset_pos = 0;

        if !video_frames.is_empty() {
            let traf = start_box(&mut moof, b"traf");
            let tfhd = start_box(&mut moof, b"tfhd");
            moof.extend_from_slice(&[0x00, 0x02, 0x00, 0x00]);
            moof.extend_from_slice(&1u32.to_be_bytes());
            end_box(&mut moof, tfhd);

            let tfdt = start_box(&mut moof, b"tfdt");
            moof.extend_from_slice(&[0x01, 0, 0, 0]);
            moof.extend_from_slice(&video_frames[0].dts.to_be_bytes());
            end_box(&mut moof, tfdt);

            let trun = start_box(&mut moof, b"trun");
            moof.extend_from_slice(&[0x01, 0x00, 0x0F, 0x01]);
            moof.extend_from_slice(&(video_frames.len() as u32).to_be_bytes());

            video_offset_pos = moof.len();
            moof.extend_from_slice(&0i32.to_be_bytes());

            for f in video_frames {
                moof.extend_from_slice(&f.duration.to_be_bytes());
                moof.extend_from_slice(&f.size.to_be_bytes());
                let flags: u32 = if f.is_keyframe {
                    0x02000000
                } else {
                    0x01010000
                };
                moof.extend_from_slice(&flags.to_be_bytes());
                moof.extend_from_slice(&f.ctts.to_be_bytes());
            }
            end_box(&mut moof, trun);
            end_box(&mut moof, traf);
        }

        if !audio_frames.is_empty() {
            let traf = start_box(&mut moof, b"traf");
            let tfhd = start_box(&mut moof, b"tfhd");
            moof.extend_from_slice(&[0x00, 0x02, 0x00, 0x00]);
            moof.extend_from_slice(&2u32.to_be_bytes());
            end_box(&mut moof, tfhd);

            let tfdt = start_box(&mut moof, b"tfdt");
            moof.extend_from_slice(&[0x01, 0, 0, 0]);
            moof.extend_from_slice(&audio_frames[0].dts.to_be_bytes());
            end_box(&mut moof, tfdt);

            let trun = start_box(&mut moof, b"trun");
            let has_audio_ctts = audio_frames.iter().any(|frame| frame.ctts != 0);
            moof.extend_from_slice(if has_audio_ctts {
                &[0x01, 0x00, 0x0B, 0x01]
            } else {
                &[0x00, 0x00, 0x03, 0x01]
            });
            moof.extend_from_slice(&(audio_frames.len() as u32).to_be_bytes());

            audio_offset_pos = moof.len();
            moof.extend_from_slice(&0i32.to_be_bytes());

            for f in audio_frames {
                moof.extend_from_slice(&f.duration.to_be_bytes());
                moof.extend_from_slice(&f.size.to_be_bytes());
                if has_audio_ctts {
                    moof.extend_from_slice(&f.ctts.to_be_bytes());
                }
            }
            end_box(&mut moof, trun);

            if self.is_opus_output() {
                let preroll = self.opus_preroll_samples();
                let mut distances = Vec::with_capacity(audio_frames.len());
                let mut history_samples: u64 =
                    self.audio_roll_history.iter().map(|&n| n as u64).sum();
                for frame in audio_frames {
                    distances.push(-(self.audio_roll_history.len() as i16));
                    let samples = opus_packet_samples(&frame.data).unwrap_or(frame.duration);
                    self.audio_roll_history.push_back(samples);
                    history_samples += samples as u64;
                    while let Some(&first) = self.audio_roll_history.front() {
                        if self.audio_roll_history.len() <= i16::MAX as usize
                            && history_samples - (first as u64) < preroll
                        {
                            break;
                        }
                        self.audio_roll_history.pop_front();
                        history_samples -= first as u64;
                    }
                }
                write_roll_groups(&mut moof, &distances, true);
            }
            end_box(&mut moof, traf);
        }

        end_box(&mut moof, header);

        let moof_size = moof.len();
        let total_v: u32 = video_frames.iter().map(|f| f.size).sum();
        let total_a: u32 = audio_frames.iter().map(|f| f.size).sum();

        if video_offset_pos > 0 {
            moof[video_offset_pos..video_offset_pos + 4]
                .copy_from_slice(&((moof_size + 8) as i32).to_be_bytes());
        }
        if audio_offset_pos > 0 {
            moof[audio_offset_pos..audio_offset_pos + 4]
                .copy_from_slice(&((moof_size + 8 + total_v as usize) as i32).to_be_bytes());
        }

        let mut segment = moof;
        segment.reserve(8 + total_v as usize + total_a as usize);
        write_box_header(&mut segment, b"mdat", 8 + total_v + total_a);
        for f in video_frames {
            segment.extend_from_slice(&f.data);
        }
        for f in audio_frames {
            segment.extend_from_slice(&f.data);
        }

        self.absolute_file_offset += segment.len() as u64;
        segment
    }
}

// --- FFI DEMUXER EXPORTS ---
#[no_mangle]
pub extern "C" fn demuxer_audio_timing_version() -> u32 {
    3
}

/// 0 = AAC, 1 = Opus
#[no_mangle]
pub extern "C" fn demuxer_set_output_audio_codec(ptr: *mut Demuxer, codec: u8) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.output_audio_format = match codec {
        1 => NativeAudioFormat::Opus,
        _ => NativeAudioFormat::Aac,
    };
}

#[no_mangle]
pub extern "C" fn demuxer_set_target_sample_rate(ptr: *mut Demuxer, sample_rate: u32) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.output_audio_sample_rate = sample_rate;
}

#[no_mangle]
pub extern "C" fn demuxer_set_output_audio_description(
    ptr: *mut Demuxer,
    desc_ptr: *const u8,
    desc_len: usize,
) -> bool {
    if ptr.is_null() || desc_ptr.is_null() || desc_len == 0 {
        return false;
    }
    let demuxer = unsafe { &mut *ptr };
    let head = unsafe { std::slice::from_raw_parts(desc_ptr, desc_len) };
    if native_audio_format("A_OPUS", head).is_none() {
        return false;
    }
    demuxer.output_opus_pre_skip = u16::from_le_bytes([head[10], head[11]]);
    demuxer.output_opus_head = head.to_vec();
    true
}

/// Returns >0 (samples appended), 0 (tail padding past end_dts skipped),
/// or -1 (invalid pointer, empty data, or malformed Opus TOC).
/// Pass `end_dts = -1` mid-stream to disable tail trimming.
#[no_mangle]
pub extern "C" fn demuxer_append_opus(
    ptr: *mut Demuxer,
    opus_ptr: *const u8,
    opus_len: usize,
    pts: i64,
    end_dts: i64,
) -> i32 {
    if ptr.is_null() || opus_ptr.is_null() || opus_len == 0 {
        return -1;
    }
    let demuxer = unsafe { &mut *ptr };
    let opus_data = unsafe { std::slice::from_raw_parts(opus_ptr, opus_len) }.to_vec();
    let Some(packet_samples) = opus_packet_samples(&opus_data) else {
        return -1;
    };

    // 5 ms tolerance at 48 kHz absorbs microsecond rounding without hiding real gaps.
    // Clamp backward jumps to `next` so fragment timestamps stay monotonic in MSE.
    const OPUS_PTS_RESYNC_SAMPLES: u64 = 240;
    let target_dts = pts.max(0) as u64;
    let dts = match demuxer.encoded_audio_next_dts {
        None => target_dts,
        Some(next) if target_dts > next.saturating_add(OPUS_PTS_RESYNC_SAMPLES) => target_dts,
        Some(next) => next,
    };

    let duration = if end_dts >= 0 {
        let remaining = (end_dts as i128) - (dts as i128);
        if remaining <= 0 {
            return 0;
        }
        remaining.min(packet_samples as i128) as u32
    } else {
        packet_samples
    };

    demuxer.encoded_audio_next_dts = Some(dts + duration as u64);
    demuxer.staged_audio_frames.push(Frame {
        size: opus_len as u32,
        data: opus_data,
        is_keyframe: true,
        dts,
        duration,
        ctts: 0, // Priming is signaled via dOps.PreSkip + elst.media_time
    });
    demuxer.staged_media_bytes = demuxer.staged_media_bytes.saturating_add(opus_len);
    duration as i32
}

#[no_mangle]
pub extern "C" fn demuxer_set_target_channels(ptr: *mut Demuxer, channels: u16) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.target_audio_channels = channels;
}

#[no_mangle]
pub extern "C" fn demuxer_create(
    video_track_id: u64,
    audio_track_id: u64,
    width: u16,
    height: u16,
    duration_ms: f64,
    codec_id_ptr: *const c_char,
) -> *mut Demuxer {
    let codec_id = unsafe {
        if codec_id_ptr.is_null() {
            "V_MPEG4/ISO/AVC".to_string()
        } else {
            CStr::from_ptr(codec_id_ptr).to_string_lossy().into_owned()
        }
    };

    let demuxer = Demuxer::new(
        video_track_id,
        audio_track_id,
        width,
        height,
        duration_ms,
        codec_id,
    );
    Box::into_raw(Box::new(demuxer))
}

#[no_mangle]
pub extern "C" fn demuxer_destroy(ptr: *mut Demuxer) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let _ = Box::from_raw(ptr);
    }
}

#[no_mangle]
pub extern "C" fn demuxer_reset(ptr: *mut Demuxer) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.reset();
}

#[no_mangle]
pub extern "C" fn demuxer_init(ptr: *mut Demuxer, chunk_ptr: *const u8, chunk_len: usize) -> u32 {
    let demuxer = unsafe { &mut *ptr };
    let chunk = unsafe { std::slice::from_raw_parts(chunk_ptr, chunk_len) };

    demuxer.last_error = None;
    demuxer.last_segment_len = 0;
    let init_segment = match demuxer.init(chunk) {
        Ok(segment) => segment,
        Err(error) => {
            eprintln!("Demuxer initialization failed: {}", error);
            demuxer.last_error = CString::new(error.replace('\0', "")).ok();
            return 0;
        }
    };

    let mut boxed_slice = init_segment.into_boxed_slice();
    demuxer.last_segment_len = boxed_slice.len(); // Store length safely!
    let segment_ptr = boxed_slice.as_mut_ptr();
    std::mem::forget(boxed_slice);

    segment_ptr as u32 // Only return the 32-bit pointer!
}

// Borrowed pointer: valid until the next init or demuxer destruction.
// JavaScript must read this immediately and must NOT call free_string on it.
#[no_mangle]
pub extern "C" fn demuxer_get_last_error(ptr: *const Demuxer) -> *const c_char {
    if ptr.is_null() {
        return std::ptr::null();
    }
    let demuxer = unsafe { &*ptr };
    demuxer
        .last_error
        .as_ref()
        .map_or(std::ptr::null(), |message| message.as_ptr())
}

#[no_mangle]
pub extern "C" fn demuxer_should_emit_segment(
    ptr: *const Demuxer,
    max_frames: usize,
    max_duration_ms: u32,
    max_bytes: usize,
) -> bool {
    if ptr.is_null() {
        return false;
    }
    unsafe { &*ptr }.should_emit_segment(max_frames, max_duration_ms, max_bytes)
}

#[no_mangle]
pub extern "C" fn demuxer_get_mp4_segment(ptr: *mut Demuxer) -> u32 {
    let demuxer = unsafe { &mut *ptr };
    let segment = demuxer.get_mp4_segment();

    let mut boxed_slice = segment.into_boxed_slice();
    demuxer.last_segment_len = boxed_slice.len(); // Store length safely!
    let segment_ptr = boxed_slice.as_mut_ptr();
    std::mem::forget(boxed_slice);

    segment_ptr as u32
}

#[no_mangle]
pub extern "C" fn demuxer_clear_subtitle_tracks(ptr: *mut Demuxer) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.subtitle_tracks.clear();
}

#[no_mangle]
pub extern "C" fn demuxer_add_subtitle_track(ptr: *mut Demuxer, track_id: u64) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    if !demuxer.subtitle_tracks.contains(&track_id) {
        demuxer.subtitle_tracks.push(track_id);
    }
}

#[no_mangle]
pub extern "C" fn demuxer_get_subtitle_count(ptr: *mut Demuxer) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.staged_subtitles.len() as u32
}

#[no_mangle]
pub extern "C" fn demuxer_pull_subtitles_json(ptr: *mut Demuxer) -> *mut c_char {
    let demuxer = unsafe { &mut *ptr };

    // 1. Convert the queue to a JSON string
    let json_string =
        serde_json::to_string(&demuxer.staged_subtitles).unwrap_or_else(|_| "[]".to_string());

    // 2. Clear the queue so we don't send the same subtitles twice!
    demuxer.staged_subtitles.clear();

    // 3. Pass it safely to C/WebAssembly memory
    let c_str = std::ffi::CString::new(json_string).unwrap();
    c_str.into_raw()
}

#[no_mangle]
pub extern "C" fn demuxer_get_mfra_box(ptr: *mut Demuxer) -> u32 {
    let demuxer = unsafe { &mut *ptr };

    let mut tfra: Vec<u8> = Vec::new();

    tfra.extend_from_slice(&[0, 0, 0, 0, b't', b'f', b'r', b'a']);
    tfra.extend_from_slice(&[1, 0, 0, 0]); // Version 1
    tfra.extend_from_slice(&1u32.to_be_bytes()); // Track ID = 1
    tfra.extend_from_slice(&[0, 0, 0, 0]); // lengths

    let entry_count = demuxer.mfra_ledger.len() as u32;
    tfra.extend_from_slice(&entry_count.to_be_bytes());

    for entry in &demuxer.mfra_ledger {
        tfra.extend_from_slice(&entry.time.to_be_bytes());
        tfra.extend_from_slice(&entry.offset.to_be_bytes());
        tfra.extend_from_slice(&[1, 1, 1]); // traf/trun/sample defaults
    }

    let tfra_size = tfra.len() as u32;
    tfra[0..4].copy_from_slice(&tfra_size.to_be_bytes());

    let mut mfro: Vec<u8> = Vec::new();
    let mfro_size: u32 = 16;
    let total_mfra_size = 8 + tfra_size + mfro_size;

    mfro.extend_from_slice(&mfro_size.to_be_bytes());
    mfro.extend_from_slice(b"mfro");
    mfro.extend_from_slice(&[0, 0, 0, 0]);
    mfro.extend_from_slice(&total_mfra_size.to_be_bytes());

    let mut mfra: Vec<u8> = Vec::new();
    mfra.extend_from_slice(&total_mfra_size.to_be_bytes());
    mfra.extend_from_slice(b"mfra");
    mfra.extend_from_slice(&tfra);
    mfra.extend_from_slice(&mfro);

    // Pass to JS
    let mut boxed_slice = mfra.into_boxed_slice();
    demuxer.last_segment_len = boxed_slice.len();
    let segment_ptr = boxed_slice.as_mut_ptr();
    std::mem::forget(boxed_slice);

    segment_ptr as u32
}

// JS calls this to get the length
#[no_mangle]
pub extern "C" fn demuxer_get_last_len(ptr: *mut Demuxer) -> u32 {
    let demuxer = unsafe { &mut *ptr };
    demuxer.last_segment_len as u32
}

#[no_mangle]
pub extern "C" fn demuxer_parse_chunk(
    ptr: *mut Demuxer,
    chunk_ptr: *const u8,
    chunk_len: usize,
    is_final: bool,
) -> usize {
    let demuxer = unsafe { &mut *ptr };
    let chunk = unsafe { std::slice::from_raw_parts(chunk_ptr, chunk_len) };
    demuxer.parse_chunk(chunk, is_final)
}

// UTILS
fn read_vint(data: &[u8]) -> (u64, usize) {
    if data.is_empty() {
        return (0, 0);
    }
    let v = data[0];

    let len = if v & 0x80 != 0 {
        1
    } else if v & 0x40 != 0 {
        2
    } else if v & 0x20 != 0 {
        3
    } else if v & 0x10 != 0 {
        4
    } else if v & 0x08 != 0 {
        5
    } else if v & 0x04 != 0 {
        6
    } else if v & 0x02 != 0 {
        7
    } else if v & 0x01 != 0 {
        8
    } else {
        return (0, 0);
    };

    if len > 8 || data.len() < len {
        return (0, 0);
    }

    let mut value = (v & (0xFF >> len)) as u64;
    for i in 1..len {
        value = (value << 8) | (data[i] as u64);
    }
    (value, len)
}
fn write_box_header(w: &mut Vec<u8>, box_type: &[u8; 4], size: u32) {
    w.extend_from_slice(&size.to_be_bytes());
    w.extend_from_slice(box_type);
}
fn write_roll_groups(w: &mut Vec<u8>, distances: &[i16], fragment: bool) {
    let sgpd = start_box(w, b"sgpd");
    w.extend_from_slice(&[1, 0, 0, 0]);
    w.extend_from_slice(b"roll");
    w.extend_from_slice(&2u32.to_be_bytes());
    w.extend_from_slice(&(distances.len() as u32).to_be_bytes());
    for distance in distances {
        w.extend_from_slice(&distance.to_be_bytes());
    }
    end_box(w, sgpd);
    let sbgp = start_box(w, b"sbgp");
    w.extend_from_slice(&[0; 4]);
    w.extend_from_slice(b"roll");
    w.extend_from_slice(&(if fragment { distances.len() as u32 } else { 0 }).to_be_bytes());
    if fragment {
        for index in 0..distances.len() {
            w.extend_from_slice(&1u32.to_be_bytes());
            w.extend_from_slice(&(0x10001 + index as u32).to_be_bytes());
        }
    }
    end_box(w, sbgp);
}

fn start_box(w: &mut Vec<u8>, box_type: &[u8; 4]) -> usize {
    let pos = w.len();
    w.extend_from_slice(&0u32.to_be_bytes());
    w.extend_from_slice(box_type);
    pos
}
fn end_box(w: &mut Vec<u8>, pos: usize) {
    let len = (w.len() - pos) as u32;
    let size_bytes = len.to_be_bytes();
    w[pos] = size_bytes[0];
    w[pos + 1] = size_bytes[1];
    w[pos + 2] = size_bytes[2];
    w[pos + 3] = size_bytes[3];
}
fn read_signed_vint(data: &[u8]) -> (i64, usize) {
    let (v, len) = read_vint(data);
    if len == 0 {
        return (0, 0);
    }
    let shift = 7 * len - 1;
    let zero_point = (1i64 << shift) - 1;
    ((v as i64) - zero_point, len)
}

fn parse_lacing(block_data: &[u8], header_len: usize) -> Vec<&[u8]> {
    let flags = block_data[header_len + 2];
    let lacing = (flags & 0x06) >> 1;
    let payload_offset = header_len + 3;

    if lacing == 0 || block_data.len() <= payload_offset {
        return vec![&block_data[payload_offset..]];
    }

    let payload = &block_data[payload_offset..];
    let num_frames = (payload[0] as usize) + 1;
    let mut pos = 1;
    let mut sizes = Vec::new();

    if lacing == 2 {
        let size = (payload.len() - 1) / num_frames;
        for _ in 0..num_frames {
            sizes.push(size);
        }
    } else if lacing == 1 {
        let mut total = 0;
        for _ in 0..(num_frames - 1) {
            let mut s = 0;
            while pos < payload.len() && payload[pos] == 255 {
                s += 255;
                pos += 1;
            }
            if pos < payload.len() {
                s += payload[pos] as usize;
                pos += 1;
            }
            sizes.push(s);
            total += s;
        }
        sizes.push(payload.len() - pos - total);
    } else if lacing == 3 {
        if pos >= payload.len() {
            return vec![payload];
        }

        let (v, len) = read_vint(&payload[pos..]);
        pos += len;
        sizes.push(v as usize);
        let mut total = v as usize;
        let mut last_size = v as i64;

        for _ in 1..(num_frames - 1) {
            if pos >= payload.len() {
                break;
            }

            let (diff, len) = read_signed_vint(&payload[pos..]);
            pos += len;
            last_size += diff;
            sizes.push(last_size as usize);
            total += last_size as usize;
        }
        if payload.len() >= pos + total {
            sizes.push(payload.len() - pos - total);
        } else {
            sizes.push(0);
        }
    }

    let mut frames = Vec::new();
    for s in sizes {
        if pos + s <= payload.len() {
            frames.push(&payload[pos..pos + s]);
            pos += s;
        }
    }
    frames
}

#[cfg(test)]
mod parse_chunk_tests {
    use super::*;

    fn hevc_private() -> Vec<u8> {
        let mut private = vec![
            1, 2, 0x20, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 120, 0xf0, 0, 0xfc, 0xfd, 0xfa, 0xfa, 0, 0,
            0x0f, 3,
        ];
        for kind in 32..=34 {
            private.extend_from_slice(&[kind, 0, 1, 0, 3, kind << 1, 1, 0xaa]);
        }
        private
    }

    #[test]
    fn hevc_codec_strings_follow_profile_tier_level_and_constraints() {
        let private = hevc_private();
        let config = HevcConfig::parse(&private).unwrap();
        assert_eq!(config.codec_string, "hvc1.2.4.L120.90");
        assert_eq!(config.sample_entry(), b"hvc1");
        for index in [23, 31, 39] {
            assert_eq!(config.data[index] & 0x80, 0x80);
        }
        let mut high_tier = private.clone();
        high_tier[1] = 0xa2; // Profile space B, high tier, Main 10.
        high_tier[11] = 1;
        assert_eq!(
            HevcConfig::parse(&high_tier).unwrap().codec_string,
            "hvc1.B2.4.H120.90.00.00.00.00.01"
        );
        let mut incomplete = private[..39].to_vec();
        incomplete[22] = 2; // No PPS: do not advertise hvc1.
        let config = HevcConfig::parse(&incomplete).unwrap();
        assert_eq!(config.codec_string, "hev1.2.4.L120.90");
        assert_eq!(config.sample_entry(), b"hev1");
        for length in 0..private.len() {
            assert!(HevcConfig::parse(&private[..length]).is_err());
        }
    }

    #[test]
    fn hvc1_samples_remove_repeated_parameter_sets_and_preserve_other_nals() {
        for length_size in [1, 2, 4] {
            let mut private = hevc_private();
            private[21] = (private[21] & 0xfc) | (length_size - 1);
            let config = HevcConfig::parse(&private).unwrap();
            let frame = [40, 1, 0x12, 0x34]; // IDR_N_LP.
            let prefix = |nal: &[u8]| {
                let length = (nal.len() as u32).to_be_bytes();
                [length[4 - length_size as usize..].to_vec(), nal.to_vec()].concat()
            };
            let mut sample = Vec::new();
            for parameter in &config.parameter_sets {
                sample.extend(prefix(parameter));
            }
            sample.extend(prefix(&frame));
            let expected = prefix(&frame);
            assert_eq!(config.package_sample(&sample).unwrap(), expected);
            assert!(config.package_sample(&sample[..sample.len() - 1]).is_err());
            assert!(config.package_sample(&prefix(&[64, 1, 0xbb])).is_err());
            // Repackaged sizes must reach both trun and mdat, not the MKV size.
            let mut demuxer = Demuxer::new(1, 0, 1920, 1080, 0.0, "V_MPEGH/ISO/HEVC".into());
            demuxer.hevc_config = Some(config);
            let block = [&[0x81, 0, 0, 0x80][..], &sample].concat();
            demuxer.stage_media_block(&block, true, 0).unwrap();
            assert_eq!(demuxer.staged_video_frames[0].size, expected.len() as u32);
            assert_eq!(demuxer.staged_media_bytes, expected.len());
            let fragment = demuxer.get_mp4_segment();
            let mdat = fragment.windows(4).position(|tag| tag == b"mdat").unwrap();
            assert_eq!(&fragment[mdat + 4..], &expected);
        }
    }

    fn ebml_element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_vec();
        if payload.len() < 127 {
            bytes.push(0x80 | payload.len() as u8);
        } else {
            assert!(payload.len() < 16383);
            bytes.extend_from_slice(&(0x4000u16 | payload.len() as u16).to_be_bytes());
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    fn header_with_audio(codec: &[u8], private: &[u8]) -> Vec<u8> {
        let mut video = element(0xD7, &[1]);
        video.extend(element(0x83, &[1]));
        video.extend(element(0x86, b"V_MPEG4/ISO/AVC"));
        video.extend(ebml_element(
            &[0x63, 0xA2],
            &[1, 0x42, 0, 0x1e, 0xff, 0xe0, 0],
        ));
        let mut audio = element(0xD7, &[2]);
        audio.extend(element(0x83, &[2]));
        audio.extend(ebml_element(&[0x86], codec));
        if !private.is_empty() {
            audio.extend(ebml_element(&[0x63, 0xA2], private));
        }
        let mut tracks = ebml_element(&[0xAE], &video);
        tracks.extend(ebml_element(&[0xAE], &audio));
        let mut bytes = ebml_element(&[0x1A, 0x45, 0xDF, 0xA3], &[]);
        bytes.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0xff]);
        bytes.extend(ebml_element(&[0x16, 0x54, 0xAE, 0x6B], &tracks));
        bytes
    }

    #[test]
    fn dts_initializes_decoder_and_uses_aac_output() {
        let header = header_with_audio(b"A_DTS", &[]);
        let info = get_mkv_info_fast_json(header.as_ptr(), header.len());
        let metadata: serde_json::Value =
            unsafe { serde_json::from_str(CStr::from_ptr(info).to_str().unwrap()).unwrap() };
        free_string(info);
        let audio = metadata["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|track| track["codec_id"] == "A_DTS")
            .unwrap();
        assert_eq!(audio["codec_string"], "dts");
        assert_eq!(audio["native_mp4"], false);

        let mut demuxer = Demuxer::new(1, 2, 1920, 1080, 0.0, "V_MPEG4/ISO/AVC".into());
        assert!(demuxer.needs_transcode);
        // This calls the actual linked FFmpeg decoder: it fails when dca is
        // omitted from the build, even though Rust recognizes the codec ID.
        let init = demuxer.init(&header).unwrap();
        assert_eq!(demuxer.audio_codec_id, "A_DTS");
        assert!(init.windows(4).any(|tag| tag == b"mp4a"));
        assert!(init.windows(4).any(|tag| tag == b"esds"));
    }

    #[test]
    fn native_opus_and_flac_get_their_own_mp4_sample_entries() {
        let mut opus = b"OpusHead".to_vec();
        opus.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        assert_eq!(
            native_audio_format("A_OPUS", &opus),
            Some(NativeAudioFormat::Opus)
        );
        let mut demuxer = Demuxer::new(1, 2, 1920, 1080, 0.0, "V_MPEG4/ISO/AVC".into());
        demuxer.needs_transcode = false;
        let init = demuxer.init(&header_with_audio(b"A_OPUS", &opus)).unwrap();
        assert!(init.windows(4).any(|tag| tag == b"Opus"));
        assert!(init.windows(4).any(|tag| tag == b"dOps"));
        assert!(!init.windows(4).any(|tag| tag == b"esds"));
        assert_eq!(opus_packet_samples(&[0x09, 0]), Some(1920));
        demuxer.staged_audio_frames.push(Frame {
            data: vec![0x09, 0],
            size: 2,
            is_keyframe: true,
            dts: 0,
            duration: 1920,
            ctts: 0,
        });
        let fragment = demuxer.get_mp4_segment();
        let trun = fragment.windows(4).position(|tag| tag == b"trun").unwrap();
        assert_eq!(&fragment[trun + 16..trun + 20], &1920u32.to_be_bytes());

        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0x80, 0, 0, 34]);
        let mut stream_info = [0u8; 34];
        stream_info[10..14].copy_from_slice(&[0x0b, 0xb8, 0x02, 0xf0]);
        flac.extend_from_slice(&stream_info);
        assert_eq!(
            native_audio_format("A_FLAC", &flac),
            Some(NativeAudioFormat::Flac)
        );
        let mut demuxer = Demuxer::new(1, 2, 1920, 1080, 0.0, "V_MPEG4/ISO/AVC".into());
        demuxer.needs_transcode = false;
        let init = demuxer.init(&header_with_audio(b"A_FLAC", &flac)).unwrap();
        assert!(init.windows(4).any(|tag| tag == b"fLaC"));
        assert!(init.windows(4).any(|tag| tag == b"dfLa"));
        assert!(!init.windows(4).any(|tag| tag == b"esds"));
        assert_eq!(flac_frame_samples(&[0xff, 0xf8, 0xc0, 0, 0, 0]), Some(4096));
        demuxer.staged_audio_frames.push(Frame {
            data: vec![0xff, 0xf8, 0xc0, 0, 0, 0],
            size: 6,
            is_keyframe: true,
            dts: 0,
            duration: 4096,
            ctts: 0,
        });
        let fragment = demuxer.get_mp4_segment();
        let trun = fragment.windows(4).position(|tag| tag == b"trun").unwrap();
        assert_eq!(&fragment[trun + 16..trun + 20], &4096u32.to_be_bytes());
    }

    #[test]
    fn long_laced_opus_block_keeps_audio_clock_monotonic() {
        let mut opus = b"OpusHead".to_vec();
        opus.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        let mut demuxer = Demuxer::new(1, 2, 1920, 1080, 0.0, "V_MPEG4/ISO/AVC".into());
        demuxer.needs_transcode = false;
        demuxer.init(&header_with_audio(b"A_OPUS", &opus)).unwrap();

        let mut payload = element(0xE7, &[0]);
        payload.extend(simple_block(&[1]));
        // Thirty 20 ms packets cross the 500 ms clock-reconciliation threshold.
        let mut block = vec![0x82, 0, 0, 0x84, 29];
        for _ in 0..30 {
            block.extend_from_slice(&[0x08, 0]);
        }
        payload.extend(element(0xA3, &block));
        demuxer.parse_chunk(&cluster(&payload, false), true);

        assert!(!demuxer.parse_failed);
        assert_eq!(demuxer.raw_audio_queue.len(), 0);
        assert_eq!(demuxer.staged_audio_frames.len(), 30);
        for (index, frame) in demuxer.staged_audio_frames.iter().enumerate() {
            assert_eq!(frame.data, [0x08, 0]);
            assert_eq!(frame.dts, index as u64 * 960);
            assert_eq!(frame.duration, 960);
        }
        assert_eq!(demuxer.audio_base_decode_time, 30 * 960);

        let mut next = element(0xE7, &[0x02, 0x58]); // 600 ms
        next.extend(element(0xA3, &[0x82, 0, 0, 0x80, 0x08, 0]));
        demuxer.parse_chunk(&cluster(&next, false), true);
        assert_eq!(demuxer.staged_audio_frames[30].dts, 30 * 960);

        let mut discontinuity = element(0xE7, &[0x07, 0xd0]); // 2000 ms
        discontinuity.extend(element(0xA3, &[0x82, 0, 0, 0x80, 0x08, 0]));
        demuxer.parse_chunk(&cluster(&discontinuity, false), true);
        assert_eq!(demuxer.staged_audio_frames[31].dts, 2 * 48000);
    }

    #[test]
    fn long_laced_flac_block_keeps_audio_clock_monotonic() {
        let mut flac = b"fLaC".to_vec();
        flac.extend_from_slice(&[0x80, 0, 0, 34]);
        let mut stream_info = [0u8; 34];
        stream_info[10..14].copy_from_slice(&[0x0b, 0xb8, 0x02, 0xf0]);
        flac.extend_from_slice(&stream_info);
        let mut demuxer = Demuxer::new(1, 2, 1920, 1080, 0.0, "V_MPEG4/ISO/AVC".into());
        demuxer.needs_transcode = false;
        demuxer.init(&header_with_audio(b"A_FLAC", &flac)).unwrap();

        let packet = [0xff, 0xf8, 0xc0, 0, 0, 0];
        let mut block = vec![0x82, 0, 0, 0x84, 7];
        for _ in 0..8 {
            block.extend_from_slice(&packet);
        }
        let mut payload = element(0xE7, &[0]);
        payload.extend(element(0xA3, &block));
        demuxer.parse_chunk(&cluster(&payload, false), true);

        assert!(!demuxer.parse_failed);
        assert_eq!(demuxer.staged_audio_frames.len(), 8);
        for (index, frame) in demuxer.staged_audio_frames.iter().enumerate() {
            assert_eq!(frame.dts, index as u64 * 4096);
            assert_eq!(frame.duration, 4096);
        }
        assert_eq!(demuxer.audio_base_decode_time, 8 * 4096);
    }

    fn element(id: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 127);
        let mut bytes = vec![id, 0x80 | payload.len() as u8];
        bytes.extend_from_slice(payload);
        bytes
    }

    fn block(track: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80 | track, 0, 0, flags];
        bytes.extend_from_slice(payload);
        element(0xA1, &bytes)
    }

    fn cluster(payload: &[u8], unknown_size: bool) -> Vec<u8> {
        assert!(payload.len() < 127);
        let mut bytes = vec![0x1F, 0x43, 0xB6, 0x75];
        if unknown_size {
            bytes.extend([0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        } else {
            bytes.push(0x80 | payload.len() as u8);
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    fn simple_block(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x81, 0, 0, 0x80];
        bytes.extend_from_slice(payload);
        element(0xA3, &bytes)
    }

    #[test]
    fn grouped_blocks_use_group_metadata_and_simple_blocks_keep_their_flag() {
        let mut cluster = element(0xE7, &[10]);

        let mut dependent = block(1, 0x80, &[1, 2]);
        dependent.extend(element(0x9B, &[40]));
        dependent.extend([0x75, 0xA2, 0x81, 0]); // DiscardPadding
        dependent.extend(element(0xFB, &[0xFF])); // ReferenceBlock after Block
        cluster.extend(element(0xA0, &dependent));

        let independent = block(1, 0, &[3, 4]);
        cluster.extend(element(0xA0, &independent));

        let mut subtitle = element(0x9B, &[50]); // Duration before Block
        subtitle.extend(block(3, 0, b"hello"));
        cluster.extend(element(0xA0, &subtitle));

        cluster.extend(element(0xA0, &block(2, 0, &[5, 6])));
        cluster.extend(element(0xA3, &[0x81, 0, 0, 0x80, 7]));

        assert!(cluster.len() < 127);
        let mut bytes = vec![0x1F, 0x43, 0xB6, 0x75, 0x80 | cluster.len() as u8];
        bytes.extend(cluster);

        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        demuxer.needs_transcode = false;
        demuxer.subtitle_tracks.push(3);
        assert_eq!(demuxer.parse_chunk(&bytes, true), 3);
        assert_eq!(demuxer.staged_video_frames[0].data, [1, 2]);
        assert!(!demuxer.staged_video_frames[0].is_keyframe);
        assert_eq!(demuxer.staged_video_frames[1].data, [3, 4]);
        assert!(demuxer.staged_video_frames[1].is_keyframe);
        assert_eq!(demuxer.staged_video_frames[2].data, [7]);
        assert!(demuxer.staged_video_frames[2].is_keyframe);
        assert_eq!(demuxer.staged_audio_frames.len(), 1);
        assert_eq!(demuxer.staged_audio_frames[0].data, [5, 6]);
        assert_eq!(demuxer.staged_subtitles.len(), 1);
        assert_eq!(demuxer.staged_subtitles[0].start_ms, 10);
        assert_eq!(demuxer.staged_subtitles[0].duration_ms, 50);
        assert_eq!(demuxer.staged_subtitles[0].text, "hello");
    }

    #[test]
    fn unselected_simple_blocks_and_block_groups_are_skipped_across_chunks() {
        let mut payload = element(0xE7, &[10]);
        let mut unselected = vec![0x83, 0, 0, 0x80];
        unselected.extend_from_slice(&[9; 40]);
        payload.extend(element(0xA3, &unselected));
        payload.extend(element(0xA0, &block(4, 0, &[8; 30])));
        payload.extend(simple_block(&[1, 2]));
        payload.extend(element(0xA3, &[0x82, 0, 0, 0x80, 0x08, 0]));
        let bytes = cluster(&payload, false);

        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        demuxer.needs_transcode = false;
        demuxer.audio_codec_id = "A_OPUS".into();
        for part in bytes.chunks(7) {
            demuxer.parse_chunk(part, false);
            assert!(!demuxer.parse_failed);
        }
        assert_eq!(demuxer.staged_video_frames.len(), 1);
        assert_eq!(demuxer.staged_video_frames[0].data, [1, 2]);
        assert_eq!(demuxer.staged_audio_frames.len(), 1);
        assert_eq!(demuxer.staged_audio_frames[0].data, [0x08, 0]);
        assert_eq!(demuxer.staged_audio_frames[0].dts, 480);
        assert!(demuxer.raw_audio_queue.is_empty());
        assert!(demuxer.buffer.is_empty());
    }

    #[test]
    fn cluster_id_in_payload_does_not_split_known_sized_cluster() {
        let signature = [0x1F, 0x43, 0xB6, 0x75];
        let mut first = element(0xE7, &[1]);
        first.extend(simple_block(&signature));
        first.extend(simple_block(&[9]));
        let mut input = cluster(&first, false);
        input.extend(cluster(&simple_block(&[10]), false));

        let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        for piece in input.chunks(2) {
            demuxer.parse_chunk(piece, false);
            assert!(!demuxer.parse_failed);
        }
        assert_eq!(demuxer.staged_video_frames.len(), 3);
        assert_eq!(demuxer.staged_video_frames[0].data, signature);
        assert_eq!(demuxer.staged_video_frames[1].data, [9]);
        assert_eq!(demuxer.staged_video_frames[2].data, [10]);
        assert!(demuxer.buffer.is_empty());
    }

    #[test]
    fn unknown_sized_cluster_ends_at_next_segment_child() {
        let signature = [0x1F, 0x43, 0xB6, 0x75];
        let mut first = element(0xE7, &[2]);
        first.extend(element(0xEC, &[0, 0])); // Global Void inside Cluster
        first.extend(element(0xA0, &block(1, 0, &signature)));
        let first = cluster(&first, true);
        let cues = [0x1C, 0x53, 0xBB, 0x6B, 0x80];
        let second = cluster(&simple_block(&[11]), false);

        let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        assert_eq!(demuxer.parse_chunk(&first, false), 1);
        assert!(demuxer.buffer.is_empty());
        assert!(demuxer.cluster_open);
        assert_eq!(demuxer.parse_chunk(&cues[..4], false), 1);
        assert_eq!(demuxer.parse_chunk(&cues[4..], false), 1);
        assert_eq!(demuxer.staged_video_frames[0].data, signature);
        assert_eq!(demuxer.parse_chunk(&second, false), 2);
        assert_eq!(demuxer.staged_video_frames[1].data, [11]);
        assert!(!demuxer.parse_failed);
    }

    #[test]
    fn unknown_sized_cluster_closes_at_eof() {
        let bytes = cluster(&simple_block(&[12]), true);
        let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        for piece in bytes.chunks(3) {
            demuxer.parse_chunk(piece, false);
        }
        assert_eq!(demuxer.staged_video_frames.len(), 1);
        assert!(demuxer.cluster_open);
        demuxer.parse_chunk(&[], true);
        assert!(!demuxer.cluster_open);
        assert!(!demuxer.parse_failed);
    }

    #[test]
    fn malformed_cluster_is_reported_without_discarding_bytes() {
        let bytes = cluster(&[0xA3, 0x85, 0x81], false);
        let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        assert_eq!(demuxer.parse_chunk(&bytes, true), 0);
        assert!(demuxer.parse_failed);
        assert!(demuxer.last_error.is_some());
        assert_eq!(demuxer.buffer, bytes[5..]);
    }

    #[test]
    fn segment_budgets_cover_low_fps_bytes_and_reset() {
        let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        demuxer.needs_transcode = false;
        demuxer.frame_duration = 45_000; // Two frames per second.
        let bytes = cluster(&simple_block(&[1, 2, 3]), false);
        demuxer.parse_chunk(&bytes, false);
        assert!(!demuxer.should_emit_segment(30, 1000, 1024));
        assert!(demuxer.should_emit_segment(0, 0, 3));
        assert!(demuxer.should_emit_segment(1, 0, 0));
        demuxer.parse_chunk(&bytes, true);
        assert!(demuxer.should_emit_segment(30, 1000, 1024));
        assert_eq!(demuxer.staged_media_bytes, 6);
        assert!(!demuxer.get_mp4_segment().is_empty());
        assert!(!demuxer.should_emit_segment(1, 1, 1));
        demuxer.parse_chunk(&bytes, false);
        demuxer.reset();
        assert_eq!(demuxer.staged_media_bytes, 0);
        assert!(!demuxer.should_emit_segment(1, 1, 1));
    }

    #[test]
    fn audio_without_video_triggers_duration_and_payload_budgets() {
        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        demuxer.needs_transcode = false;
        demuxer.audio_codec_id = "A_OPUS".into();
        let mut payload = element(0xE7, &[0]);
        // Fixed lacing: fifty 20 ms Opus packets in a single block.
        let mut block = vec![0x82, 0, 0, 0x84, 49];
        for _ in 0..50 {
            block.extend_from_slice(&[0x08, 0]);
        }
        payload.extend(element(0xA3, &block));
        demuxer.parse_chunk(&cluster(&payload, false), true);
        assert!(!demuxer.parse_failed);
        assert!(demuxer.staged_video_frames.is_empty());
        assert_eq!(demuxer.staged_media_bytes, 100);
        assert!(!demuxer.should_emit_segment(30, 1001, 101));
        assert!(demuxer.should_emit_segment(30, 1000, 101));
        assert!(demuxer.should_emit_segment(30, 1001, 100));
        demuxer.get_mp4_segment();
        assert!(!demuxer.should_emit_segment(1, 1, 1));
    }

    #[test]
    fn encoded_aac_contributes_to_segment_budgets() {
        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        let aac = [1u8, 2, 3];
        demuxer_append_aac(&mut demuxer, aac.as_ptr(), aac.len(), 48_000, 1024);
        assert!(demuxer.should_emit_segment(30, 1000, 3));
        assert!(!demuxer.should_emit_segment(30, 22, 4));
        assert!(demuxer.should_emit_segment(30, 21, 4));
        assert_eq!(demuxer.staged_media_bytes, 3);
    }

    #[test]
    fn aac_priming_and_trimmed_tail_keep_distinct_decode_timestamps() {
        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        let bytes = [1u8, 2];
        demuxer_append_aac(&mut demuxer, bytes.as_ptr(), 2, -1024, 1024);
        demuxer_append_aac(&mut demuxer, bytes.as_ptr(), 2, 0, 648);
        assert_eq!(demuxer.staged_audio_frames[0].dts, 0);
        assert_eq!(demuxer.staged_audio_frames[1].dts, 1024);
        assert_eq!(demuxer.staged_audio_frames[0].ctts, -1024);
        assert_eq!(demuxer.staged_audio_frames[1].ctts, -1024);
        let fragment = demuxer.get_mp4_segment();
        let trun = fragment.windows(4).position(|tag| tag == b"trun").unwrap();
        assert_eq!(&fragment[trun + 4..trun + 8], &[1, 0, 0x0b, 1]);
        assert_eq!(&fragment[trun + 28..trun + 32], &648u32.to_be_bytes());
        demuxer.reset();
        demuxer_append_aac(&mut demuxer, bytes.as_ptr(), 2, 48_000, 1024);
        assert_eq!(demuxer.staged_audio_frames[0].dts, 48_000);
        assert_eq!(demuxer.staged_audio_frames[0].ctts, 0);
    }

    #[test]
    fn discard_padding_is_distributed_over_laced_packets() {
        for padding_ns in [-30_000_000i64, 30_000_000] {
            let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
            demuxer.initialized = true;
            demuxer.audio_codec_id = "A_OPUS".into();
            let mut block = vec![0x82, 0, 0, 0x84, 2];
            for _ in 0..3 {
                block.extend_from_slice(&[0xf8, 0xff, 0xfe]);
            }
            let mut group = element(0xA1, &block);
            group.extend(ebml_element(&[0x75, 0xA2], &padding_ns.to_be_bytes()));
            demuxer.parse_chunk(&cluster(&element(0xA0, &group), false), true);
            assert!(!demuxer.parse_failed);
            let trims: Vec<_> = demuxer
                .raw_audio_queue
                .iter()
                .map(|packet| (packet.trim_start, packet.trim_end))
                .collect();
            assert_eq!(
                trims,
                if padding_ns < 0 {
                    vec![(960, 0), (480, 0), (0, 0)]
                } else {
                    vec![(0, 0), (0, 480), (0, 960)]
                }
            );
        }
    }

    #[test]
    fn reordered_video_keeps_the_decode_clock_encoded_by_trun() {
        // Deep HEVC reorder: a reference frame is >500 ms ahead of DTS.
        // Validate the timestamps reconstructed from the actual MP4 bytes,
        // not just the in-memory Frame values.
        for start_ms in [0u64, 60_000] {
            let mut demuxer = Demuxer::new(1, 0, 0, 0, 0.0, String::new());
            demuxer.needs_transcode = false;
            demuxer.current_cluster_time = start_ms;
            let order = [0i16, 667, 334, 42, 83, 125, 167, 209, 250, 292];
            let mut next_dts = start_ms * 90;
            for batch in order.chunks(5) {
                for &time in batch {
                    let mut block = vec![0x81];
                    block.extend_from_slice(&time.to_be_bytes());
                    block.extend_from_slice(&[0x80, 1]);
                    demuxer.stage_media_block(&block, time == 0, 0).unwrap();
                }
                let segment = demuxer.get_mp4_segment();
                let tfdt = segment.windows(4).position(|t| t == b"tfdt").unwrap();
                let mut dts = u64::from_be_bytes(segment[tfdt + 8..tfdt + 16].try_into().unwrap());
                assert_eq!(dts, next_dts);
                let trun = segment.windows(4).position(|t| t == b"trun").unwrap();
                for (index, &time) in batch.iter().enumerate() {
                    let sample = trun + 16 + index * 16;
                    let duration =
                        u32::from_be_bytes(segment[sample..sample + 4].try_into().unwrap());
                    let offset =
                        i32::from_be_bytes(segment[sample + 12..sample + 16].try_into().unwrap());
                    assert_eq!(
                        dts as i64 + offset as i64,
                        (start_ms as i64 + time as i64) * 90
                    );
                    dts += duration as u64;
                }
                next_dts = dts;
            }
            demuxer.reset();
            demuxer.current_cluster_time = 90_000;
            demuxer
                .stage_media_block(&[0x81, 0, 0, 0x80, 1], true, 0)
                .unwrap();
            assert_eq!(demuxer.staged_video_frames[0].dts, 90_000 * 90);
        }
    }

    #[test]
    fn audio_timestamps_retain_sub_millisecond_precision() {
        let mut demuxer = Demuxer::new(1, 2, 0, 0, 0.0, String::new());
        demuxer.initialized = true;
        demuxer.needs_transcode = false;
        demuxer.timestamp_scale = 500_000;
        demuxer.audio_codec_id = "A_OPUS".into();
        let mut payload = element(0xE7, &[1]);
        payload.extend(element(0xA3, &[0x82, 0, 0, 0x80, 0xf8, 0xff, 0xfe]));
        demuxer.parse_chunk(&cluster(&payload, false), true);
        assert!(!demuxer.parse_failed);
        assert_eq!(demuxer.staged_audio_frames[0].dts, 24);
    }
}

// WRAPPERS FOR C

#[no_mangle]
pub extern "C" fn demuxer_get_last_audio_dts(ptr: *mut Demuxer) -> u64 {
    let demuxer = unsafe { &mut *ptr };
    demuxer.last_audio_dts
}

#[no_mangle]
pub extern "C" fn demuxer_decode_next_audio_frame(ptr: *mut Demuxer) -> i32 {
    let demuxer = unsafe { &mut *ptr };
    let src_rate = demuxer.audio_sample_rate as i128;
    let out_rate = demuxer.effective_audio_sample_rate() as i128;

    while let Some(packet) = demuxer.raw_audio_queue.pop_front() {
        let frame = packet.frame;
        let raw_pts = frame.dts as i64 - demuxer.audio_delay_samples as i64;
        let pts = if src_rate > 0 && out_rate > 0 && src_rate != out_rate {
            ((raw_pts as i128 * out_rate) / src_rate) as i64
        } else {
            raw_pts
        };
        let samples = unsafe {
            decode_audio(
                frame.data.as_ptr(),
                frame.data.len() as i32,
                pts,
                packet.trim_start,
                packet.trim_end,
            )
        };
        if samples < 0 {
            return samples;
        }
        if samples > 0 {
            demuxer.last_audio_dts = unsafe { get_decoded_audio_dts() }.max(0) as u64;
            return samples;
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn demuxer_flush_audio(ptr: *mut Demuxer) -> i32 {
    let demuxer = unsafe { &mut *ptr };
    if !demuxer.needs_transcode {
        return 0;
    }
    let samples = unsafe { flush_audio() };
    if samples > 0 {
        demuxer.last_audio_dts = unsafe { get_decoded_audio_dts() }.max(0) as u64;
    }
    samples
}

#[no_mangle]
pub extern "C" fn demuxer_set_transcode_mode(ptr: *mut Demuxer, transcode: bool) {
    if ptr.is_null() {
        return;
    }
    let demuxer = unsafe { &mut *ptr };
    demuxer.needs_transcode = transcode;
}

// JS calls this when the Hardware Encoder finishes making an AAC chunk
#[no_mangle]
pub extern "C" fn demuxer_append_aac(
    ptr: *mut Demuxer,
    aac_ptr: *const u8,
    aac_len: usize,
    pts: i64,
    duration: u32,
) {
    let demuxer = unsafe { &mut *ptr };
    if duration == 0 {
        return;
    }
    let dts = demuxer.encoded_audio_next_dts.unwrap_or(pts.max(0) as u64);
    demuxer.encoded_audio_next_dts = Some(dts + duration as u64);

    // Copy the AAC bytes from WebAssembly memory safely into Rust
    let aac_data = unsafe { std::slice::from_raw_parts(aac_ptr, aac_len) }.to_vec();

    // Put it in the final queue for the MP4
    demuxer.staged_audio_frames.push(Frame {
        size: aac_len as u32,
        data: aac_data,
        is_keyframe: true,
        dts: dts,
        duration,
        ctts: (pts - dts as i64) as i32,
    });
    demuxer.staged_media_bytes = demuxer.staged_media_bytes.saturating_add(aac_len);
}

fn main() {}

//source ~/emsdk/emsdk_env.sh
//cd "/home/manos/Documents/Projects/MKV Transcoder/streaming-engine"
//cargo build --offline --release --target wasm32-unknown-emscripten
