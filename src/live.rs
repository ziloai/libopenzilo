// SPDX-License-Identifier: MPL-2.0
use crate::{
    device::validate_opus, invalid, protocol::Reader, recording_config_body, Packet,
    RecordingConfig, Result,
};
use std::sync::Mutex;

const MAX_LIVE_PACKET_BYTES: u32 = 100;

#[derive(Clone, Debug, uniffi::Record)]
pub struct LiveStart {
    pub session_id: u32,
    pub record_time: u32,
    pub sample_rate: u16,
    pub channels: u8,
    pub codec: u8,
}
#[derive(Clone, Debug, uniffi::Record)]
pub struct LiveData {
    pub session_id: u32,
    pub sequence: u32,
    pub byte_offset: u32,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug, uniffi::Record)]
pub struct LiveEnd {
    pub error_code: u16,
    pub session_id: u32,
    pub produced_bytes: u32,
    pub sent_bytes: u32,
    pub dropped_frames: u32,
}
#[derive(Clone, Debug, uniffi::Enum)]
pub enum LiveEvent {
    Start { value: LiveStart },
    Data { value: LiveData },
    End { value: LiveEnd },
}
#[derive(Clone, Debug, uniffi::Record)]
pub struct LiveGap {
    pub session_id: u32,
    pub sequence: u32,
    pub byte_offset: u32,
    pub missing_frames: u32,
    pub missing_bytes: u32,
}
#[derive(Clone, Debug, uniffi::Enum)]
pub enum LivePreviewEvent {
    Start { value: LiveStart },
    Gap { value: LiveGap },
    Data { value: LiveData },
    End { value: LiveEnd },
}
#[uniffi::export]
pub fn parse_live_start(body: Vec<u8>) -> Result<LiveStart> {
    if body.len() != 20 {
        return Err(invalid("Invalid live START length"));
    }
    let mut r = Reader::new(&body);
    let id = r.u32()?;
    let a = r.u32()?;
    let time = r.u32()?;
    let b = r.u32()?;
    let rate = r.u16()?;
    let channels = r.u8()?;
    let codec = r.u8()?;
    if id == 0 || a != 0 || b != 0 || rate != 16000 || !(1..=2).contains(&channels) || codec != 3 {
        return Err(invalid("Unsupported live START format"));
    }
    Ok(LiveStart {
        session_id: id,
        record_time: time,
        sample_rate: rate,
        channels,
        codec,
    })
}
#[uniffi::export]
pub fn parse_live_data(body: Vec<u8>, channels: u8) -> Result<LiveData> {
    if body.len() < 15 {
        return Err(invalid("Truncated live DATA"));
    }
    let mut r = Reader::new(&body);
    let id = r.u32()?;
    let seq = r.u32()?;
    let off = r.u32()?;
    let n = r.u16()? as usize;
    if id == 0 || !(1..=MAX_LIVE_PACKET_BYTES as usize).contains(&n) || r.remaining() != n {
        return Err(invalid("Invalid live DATA length or session"));
    }
    let data = r.bytes(n)?.to_vec();
    validate_opus(&data, channels as u16)?;
    Ok(LiveData {
        session_id: id,
        sequence: seq,
        byte_offset: off,
        data,
    })
}
#[uniffi::export]
pub fn parse_live_data_batch(body: Vec<u8>, channels: u8) -> Result<Vec<LiveData>> {
    if body.len() < 17 {
        return Err(invalid("Truncated live DATA_BATCH"));
    }
    let mut r = Reader::new(&body);
    let id = r.u32()?;
    let first_seq = r.u32()?;
    let mut running_off = r.u32()?;
    let frame_count = r.u8()? as usize;
    let reserved = r.u8()?;
    if id == 0 || !(1..=4).contains(&frame_count) || reserved != 0 {
        return Err(invalid("Invalid live DATA_BATCH header"));
    }
    let mut frames = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let n = r.u16()? as usize;
        if !(1..=MAX_LIVE_PACKET_BYTES as usize).contains(&n) {
            return Err(invalid("Invalid live DATA_BATCH frame length"));
        }
        let data = r.bytes(n)?.to_vec();
        validate_opus(&data, channels as u16)?;
        frames.push(LiveData {
            session_id: id,
            sequence: first_seq
                .checked_add(i as u32)
                .ok_or_else(|| invalid("Live DATA_BATCH sequence overflow"))?,
            byte_offset: running_off,
            data,
        });
        running_off = running_off
            .checked_add(n as u32)
            .ok_or_else(|| invalid("Live DATA_BATCH offset overflow"))?;
    }
    r.end()?;
    Ok(frames)
}
#[uniffi::export]
pub fn parse_live_end(body: Vec<u8>) -> Result<LiveEnd> {
    if body.len() != 22 {
        return Err(invalid("Invalid live END length"));
    }
    let mut r = Reader::new(&body);
    let error = r.u16()?;
    let id = r.u32()?;
    let reserved = r.u32()?;
    let produced = r.u32()?;
    let sent = r.u32()?;
    let dropped = r.u32()?;
    if id == 0 || reserved != 0 || sent > produced {
        return Err(invalid("Invalid live END counters or session"));
    }
    Ok(LiveEnd {
        error_code: error,
        session_id: id,
        produced_bytes: produced,
        sent_bytes: sent,
        dropped_frames: dropped,
    })
}
#[derive(Default)]
struct State {
    start: Option<LiveStart>,
    sequence: u32,
    byte_offset: u32,
    received_bytes: u32,
    missing_frames: u32,
    ended: bool,
    failed: bool,
}
/// Validates provisional live frames. Only a successful END confirms completeness.
#[derive(uniffi::Object, Default)]
pub struct LiveValidator {
    state: Mutex<State>,
}
#[uniffi::export]
impl LiveValidator {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }
    pub fn accept(&self, packet: Packet) -> Result<LiveEvent> {
        self.state
            .lock()
            .unwrap()
            .accept(packet, false)
            .map(|(_, event)| event)
    }
    pub fn accept_batch(&self, packet: Packet) -> Result<Vec<LiveEvent>> {
        if packet.command != 0x520 {
            return Ok(vec![self.accept(packet)?]);
        }
        let mut state = self.state.lock().unwrap();
        if state.ended || state.failed {
            return Err(invalid("Live stream is already closed"));
        }
        let channels = match state.start.as_ref() {
            Some(start) => start.channels,
            None => {
                state.failed = true;
                return Err(invalid("Live recording did not begin with START"));
            }
        };
        let frames = match parse_live_data_batch(packet.body, channels) {
            Ok(frames) => frames,
            Err(err) => {
                state.failed = true;
                return Err(err);
            }
        };
        let mut events = Vec::with_capacity(frames.len());
        for frame in frames {
            match validate_data(&mut state, frame, false) {
                Ok((_, event)) => events.push(event),
                Err(err) => {
                    state.failed = true;
                    return Err(err);
                }
            }
        }
        Ok(events)
    }
}

/// Allows reported loss for playback; a successful END does not imply completeness.
#[derive(uniffi::Object, Default)]
pub struct LivePreviewValidator {
    state: Mutex<State>,
}
#[uniffi::export]
impl LivePreviewValidator {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    /// Emits a Gap, if any, immediately before the DATA or END that revealed it.
    pub fn accept(&self, packet: Packet) -> Result<Vec<LivePreviewEvent>> {
        if packet.command == 0x520 {
            let mut state = self.state.lock().unwrap();
            if state.ended || state.failed {
                return Err(invalid("Live stream is already closed"));
            }
            let channels = match state.start.as_ref() {
                Some(start) => start.channels,
                None => {
                    state.failed = true;
                    return Err(invalid("Live recording did not begin with START"));
                }
            };
            let frames = match parse_live_data_batch(packet.body, channels) {
                Ok(frames) => frames,
                Err(err) => {
                    state.failed = true;
                    return Err(err);
                }
            };
            let mut events = Vec::with_capacity(frames.len() + 1);
            for frame in frames {
                let (gap, event) = match validate_data(&mut state, frame, true) {
                    Ok(v) => v,
                    Err(err) => {
                        state.failed = true;
                        return Err(err);
                    }
                };
                if let Some(value) = gap {
                    events.push(LivePreviewEvent::Gap { value });
                }
                if let LiveEvent::Data { value } = event {
                    events.push(LivePreviewEvent::Data { value });
                }
            }
            return Ok(events);
        }
        let (gap, event) = self.state.lock().unwrap().accept(packet, true)?;
        let event = match event {
            LiveEvent::Start { value } => LivePreviewEvent::Start { value },
            LiveEvent::Data { value } => LivePreviewEvent::Data { value },
            LiveEvent::End { value } => LivePreviewEvent::End { value },
        };
        let mut events = Vec::with_capacity(1 + usize::from(gap.is_some()));
        if let Some(value) = gap {
            events.push(LivePreviewEvent::Gap { value });
        }
        events.push(event);
        Ok(events)
    }
}

impl State {
    fn accept(&mut self, packet: Packet, preview: bool) -> Result<(Option<LiveGap>, LiveEvent)> {
        if self.ended || self.failed {
            return Err(invalid("Live stream is already closed"));
        }
        let result = validate(self, packet, preview);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn gap(&self, session_id: u32, frames: u32, bytes: u32) -> Option<LiveGap> {
        (frames != 0).then_some(LiveGap {
            session_id,
            sequence: self.sequence,
            byte_offset: self.byte_offset,
            missing_frames: frames,
            missing_bytes: bytes,
        })
    }
}

fn consistent_gap(frames: u32, bytes: u32) -> bool {
    let min = u64::from(frames);
    let max = u64::from(frames) * u64::from(MAX_LIVE_PACKET_BYTES);
    (min..=max).contains(&u64::from(bytes))
}

fn validate_data(
    s: &mut State,
    v: LiveData,
    preview: bool,
) -> Result<(Option<LiveGap>, LiveEvent)> {
    let start = s
        .start
        .as_ref()
        .ok_or_else(|| invalid("Live recording did not begin with START"))?;
    if v.session_id != start.session_id || v.sequence < s.sequence || v.byte_offset < s.byte_offset
    {
        return Err(invalid(
            "Live recording session, sequence or offset mismatch",
        ));
    }
    let frames = v.sequence - s.sequence;
    let bytes = v.byte_offset - s.byte_offset;
    if (!preview && frames != 0) || !consistent_gap(frames, bytes) {
        return Err(invalid(
            "Live recording session, sequence or offset mismatch",
        ));
    }
    let next_missing_frames = s
        .missing_frames
        .checked_add(frames)
        .ok_or_else(|| invalid("Live recording frame counter overflow"))?;
    let next_sequence = v
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid("Live recording sequence overflow"))?;
    let next_byte_offset = v
        .byte_offset
        .checked_add(v.data.len() as u32)
        .ok_or_else(|| invalid("Live recording byte offset overflow"))?;
    let next_received_bytes = s
        .received_bytes
        .checked_add(v.data.len() as u32)
        .ok_or_else(|| invalid("Live recording byte count overflow"))?;
    let gap = s.gap(v.session_id, frames, bytes);
    s.missing_frames = next_missing_frames;
    s.sequence = next_sequence;
    s.byte_offset = next_byte_offset;
    s.received_bytes = next_received_bytes;
    Ok((gap, LiveEvent::Data { value: v }))
}

fn validate(s: &mut State, p: Packet, preview: bool) -> Result<(Option<LiveGap>, LiveEvent)> {
    match p.command {
        0x50f => {
            if s.start.is_some() {
                return Err(invalid("Unexpected START during live recording"));
            }
            let v = parse_live_start(p.body)?;
            s.start = Some(v.clone());
            Ok((None, LiveEvent::Start { value: v }))
        }
        0x510 => {
            let start = s
                .start
                .as_ref()
                .ok_or_else(|| invalid("Live recording did not begin with START"))?;
            let v = parse_live_data(p.body, start.channels)?;
            validate_data(s, v, preview)
        }
        0x511 => {
            let start = s
                .start
                .as_ref()
                .ok_or_else(|| invalid("Live recording did not begin with START"))?;
            let v = parse_live_end(p.body)?;
            if v.session_id != start.session_id {
                return Err(invalid("Live END belongs to another recording"));
            }
            if v.error_code != 0 {
                return Err(crate::CoreError::Device { code: v.error_code });
            }
            let invalid_end = || invalid("Live recording is incomplete according to END counters");
            let frames = v
                .dropped_frames
                .checked_sub(s.missing_frames)
                .ok_or_else(invalid_end)?;
            let bytes = v
                .produced_bytes
                .checked_sub(s.byte_offset)
                .ok_or_else(invalid_end)?;
            if v.sent_bytes != s.received_bytes
                || (!preview && frames != 0)
                || s.sequence.checked_add(frames).is_none()
                || !consistent_gap(frames, bytes)
            {
                return Err(invalid_end());
            }
            let gap = s.gap(v.session_id, frames, bytes);
            s.ended = true;
            Ok((gap, LiveEvent::End { value: v }))
        }
        _ => Err(invalid("Unexpected live command")),
    }
}
#[uniffi::export]
pub fn parse_recording_config(body: Vec<u8>) -> Result<RecordingConfig> {
    let mut r = Reader::new(&body);
    r.success()?;
    if body.len() != 34 {
        return Err(invalid("Invalid audio configuration response length"));
    }
    if r.u8()? != 1 {
        return Err(invalid("Unsupported audio configuration version"));
    }
    let c = RecordingConfig {
        output: r.u8()?,
        disconnect_policy: r.u8()?,
        channels: r.u8()?,
        bitrate: r.u32()?,
        gain_left_q8: r.u16()?,
        gain_right_q8: r.u16()?,
        max_duration_ms: r.u16()?,
    };
    recording_config_body(c.clone())?;
    let profile = r.bytes(18)?;
    let sample_rate = u16::from_be_bytes([profile[0], profile[1]]);
    let frame_ms = u16::from_be_bytes([profile[2], profile[3]]);
    let codec = profile[4];
    let complexity = profile[5];
    let vbr = profile[6];
    let vbr_constraint = profile[7];
    let dtx = profile[8];
    let fec = profile[9];
    let loss = profile[10];
    let signal = u16::from_be_bytes([profile[11], profile[12]]);
    let bit_depth = profile[13];
    let max_pkt = u16::from_be_bytes([profile[14], profile[15]]);
    let app = u16::from_be_bytes([profile[16], profile[17]]);
    if sample_rate != 16000
        || frame_ms != 20
        || codec != 3
        || complexity > 10
        || vbr > 1
        || vbr_constraint > 1
        || dtx > 1
        || fec > 1
        || loss > 100
        || !matches!(signal, 3000..=3002)
        || bit_depth != 16
        || max_pkt != 100
        || app != 2048
    {
        return Err(invalid("Unsupported fixed Opus profile"));
    }
    Ok(c)
}
#[uniffi::export]
pub fn parse_session_ack(body: Vec<u8>) -> Result<u32> {
    let mut r = Reader::new(&body);
    r.success()?;
    let id = r.u32()?;
    r.end()?;
    if id == 0 {
        return Err(invalid("Invalid recording session response"));
    }
    Ok(id)
}
#[uniffi::export]
pub fn parse_success(body: Vec<u8>) -> Result<()> {
    let mut r = Reader::new(&body);
    r.success()?;
    r.end()
}
#[uniffi::export]
pub fn parse_audio_count(body: Vec<u8>) -> Result<u32> {
    let mut r = Reader::new(&body);
    r.success()?;
    let n = r.u32()?;
    r.end()?;
    Ok(n)
}
#[derive(Clone, Debug, uniffi::Record)]
pub struct ImuConfig {
    pub sample_rate_hz: u16,
    pub accel_range_g: u16,
    pub gyro_range_dps: u16,
}
#[uniffi::export]
pub fn parse_imu_config(body: Vec<u8>) -> Result<ImuConfig> {
    let mut r = Reader::new(&body);
    r.success()?;
    let v = ImuConfig {
        sample_rate_hz: r.u16()?,
        accel_range_g: r.u16()?,
        gyro_range_dps: r.u16()?,
    };
    r.end()?;
    Ok(v)
}
#[uniffi::export]
pub fn parse_live_subscription(body: Vec<u8>) -> Result<bool> {
    let mut r = Reader::new(&body);
    r.success()?;
    let v = r.u8()?;
    r.end()?;
    if v > 1 {
        return Err(invalid("Invalid live subscription response"));
    }
    Ok(v != 0)
}
#[uniffi::export]
pub fn parse_audio_record_result(body: Vec<u8>) -> Result<u32> {
    parse_audio_end(body)
}
#[uniffi::export]
pub fn parse_audio_end(body: Vec<u8>) -> Result<u32> {
    let mut r = Reader::new(&body);
    r.success()?;
    let index = r.u32()?;
    r.end()?;
    Ok(index)
}
