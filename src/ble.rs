use anyhow::anyhow;
use once_cell::sync::Lazy;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use serde::{Deserialize, Deserializer};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

static MGR: Lazy<PacketManager> = Lazy::new(PacketManager::new);

#[derive(Clone, PartialEq, Eq)]
pub struct HexBytes(Vec<u8>);

impl std::fmt::Debug for HexBytes {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> std::fmt::Result {
        fmt.write_fmt(format_args!("{:02X?}", self.0))
    }
}

#[allow(clippy::type_complexity)]
pub struct PacketCodec {
    encode: Box<dyn Fn(&dyn Any) -> anyhow::Result<Vec<u8>> + Sync + Send>,
    decode: Box<dyn Fn(&[u8]) -> anyhow::Result<GoveeBlePacket> + Sync + Send>,
    supported_skus: &'static [&'static str],
    type_id: TypeId,
}

impl PacketCodec {
    pub fn new<T: 'static>(
        supported_skus: &'static [&'static str],
        encode: impl Fn(&T) -> anyhow::Result<Vec<u8>> + 'static + Sync + Send,
        decode: impl Fn(&[u8]) -> anyhow::Result<GoveeBlePacket> + 'static + Sync + Send,
    ) -> Self {
        Self {
            encode: Box::new(move |any| {
                let type_id = TypeId::of::<T>();
                let value = any.downcast_ref::<T>().ok_or_else(|| {
                    anyhow!("cannot downcast to {type_id:?} in PacketCodec encoder")
                })?;
                (encode)(value)
            }),
            decode: Box::new(decode),
            supported_skus,
            type_id: TypeId::of::<T>(),
        }
    }
}

pub struct PacketManager {
    codec_by_sku: Mutex<HashMap<String, HashMap<TypeId, Arc<PacketCodec>>>>,
    all_codecs: Vec<Arc<PacketCodec>>,
}

impl PacketManager {
    fn map_for_sku(&self, sku: &str) -> MappedMutexGuard<'_, HashMap<TypeId, Arc<PacketCodec>>> {
        MutexGuard::map(self.codec_by_sku.lock(), |codecs| {
            codecs.entry(sku.to_string()).or_insert_with(|| {
                let mut map = HashMap::new();

                for codec in &self.all_codecs {
                    if codec.supported_skus.contains(&sku)
                        && map.insert(codec.type_id, codec.clone()).is_some()
                    {
                        eprintln!("Conflicting PacketCodecs for {sku} {:?}", codec.type_id);
                    }
                }

                map
            })
        })
    }

    fn resolve_by_sku(&self, sku: &str, type_id: &TypeId) -> anyhow::Result<Arc<PacketCodec>> {
        let map = self.map_for_sku(sku);

        map.get(type_id)
            .cloned()
            .ok_or_else(|| anyhow!("sku {sku} has no codec for type {type_id:?}"))
    }

    pub fn decode_for_sku(&self, sku: &str, data: &[u8]) -> GoveeBlePacket {
        let map = self.map_for_sku(sku);

        for codec in map.values() {
            if let Ok(value) = (codec.decode)(data) {
                return value;
            }
        }

        GoveeBlePacket::Generic(HexBytes(data.to_vec()))
    }

    pub fn encode_for_sku<T: 'static>(&self, sku: &str, value: &T) -> anyhow::Result<Vec<u8>> {
        let type_id = TypeId::of::<T>();
        let codec = self.resolve_by_sku(sku, &type_id)?;

        (codec.encode)(value)
    }

    pub fn new() -> Self {
        let mut all_codecs = vec![];

        macro_rules! encode_body {
            // Tail case: nothing to do
            ($target:expr,$input:expr,) => {};

            // Match a constant byte; emit it
            ($target:expr,$input:expr, $expected:literal, $($tail:tt)*) => {
                    $target.push($expected);
                    encode_body!($target, $input, $($tail)*);
            };

            // Match a field; emit it from the struct
            ($target:expr, $input:expr, $field_name:ident, $($tail:tt)*) => {
                    $input.$field_name.encode_param($target);
                    encode_body!($target, $input, $($tail)*);
            };
        }

        macro_rules! decode_body {
            // Tail case; verify that remaining bytes are zero
            ($target:expr, $data:expr,) => {
                while !$data.is_empty() {
                    anyhow::ensure!($data[0] == 0);
                    $data = &$data[1..];
                }
            };

            // Match a constant byte; check that it is what we expect
            ($target:expr, $data:expr, $expected:literal, $($tail:tt)*) => {
                    let maybe_byte = $data.get(0);
                    anyhow::ensure!(maybe_byte == Some(&$expected),"expected {} but got {maybe_byte:?}", $expected);
                    $data = &$data[1..];
                    decode_body!($target, $data, $($tail)*);
            };

            // Match a field; parse it into the struct
            ($target:expr, $data:expr, $field_name:ident, $($tail:tt)*) => {
                    let remain = $target.$field_name.decode_param($data)?;
                    $data = remain;
                    decode_body!($target, $data, $($tail)*);
            };
        }

        /// Helper for defining a PacketCodec.
        /// The first param is the list of SKUs which are known to support
        /// this packet.
        /// The second parameter is the name of the type which will be
        /// encoded into raw bytes when encoding. It must impl Default.
        /// The third parameter is the name of the GoveeBlePacket enum
        /// variant that holds that type.
        /// The subsequent parameters are rules that match the bytes
        /// in the packet when decoding, or form the bytes in the packet
        /// when encoding. They are listed in the same sequence that they
        /// have in the packet.
        macro_rules! packet {
            ($skus:expr, $struct:ident, $variant:ident, $($body:tt)*) => {
                PacketCodec::new(
                    $skus,
                    |input_value: &$struct| {
                        let mut bytes = vec![];
                        encode_body!(&mut bytes, input_value, $($body)*);
                        Ok(finish(bytes))
                    },
                    |data| {
                        let mut data = &data[0..data.len().saturating_sub(1)];
                        let mut value = $struct::default();
                        decode_body!(&mut value, data, $($body)*);
                        Ok(GoveeBlePacket::$variant(value))
                    }
                )
            }
        }

        all_codecs.push(packet!(
            &["H7160"],
            SetHumidifierMode,
            SetHumidifierMode,
            0x33,
            0x05,
            mode,
            param,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            NotifyHumidifierMode,
            NotifyHumidifierMode,
            0xaa,
            0x05,
            0x00,
            mode,
            param,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            HumidifierAutoMode,
            NotifyHumidifierAutoMode,
            0xaa,
            0x05,
            0x03,
            target_humidity,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            NotifyHumidifierNightlightParams,
            NotifyHumidifierNightlight,
            0xaa,
            0x1b,
            on,
            brightness,
            r,
            g,
            b,
        ));
        all_codecs.push(packet!(
            &["H7160"],
            SetHumidifierNightlightParams,
            SetHumidifierNightlight,
            0x33,
            0x1b,
            on,
            brightness,
            r,
            g,
            b,
        ));
        all_codecs.push(PacketCodec::new(
            &["Generic:Light"],
            SetSceneCode::encode,
            SetSceneCode::decode,
        ));

        all_codecs.push(packet!(
            &["Generic:Light"],
            SetDevicePower,
            SetDevicePower,
            0x33,
            0x01,
            on,
        ));

        Self {
            codec_by_sku: Mutex::new(HashMap::new()),
            all_codecs: all_codecs.into_iter().map(Arc::new).collect(),
        }
    }
}

pub trait DecodePacketParam {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]>;
    fn encode_param(&self, target: &mut Vec<u8>);
}

impl DecodePacketParam for u8 {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        *self = *data.first().ok_or_else(|| anyhow!("EOF"))?;
        Ok(&data[1..])
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(*self);
    }
}

impl DecodePacketParam for u16 {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        let lo = *data.first().ok_or_else(|| anyhow!("EOF"))?;
        let hi = *data.get(1).ok_or_else(|| anyhow!("EOF"))?;
        *self = ((hi as u16) << 8) | lo as u16;
        Ok(&data[2..])
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        let hi = (*self >> 8) as u8;
        let lo = (*self & 0xff) as u8;
        target.push(lo);
        target.push(hi);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SetHumidifierNightlightParams {
    pub on: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
}

impl From<NotifyHumidifierNightlightParams> for SetHumidifierNightlightParams {
    fn from(val: NotifyHumidifierNightlightParams) -> Self {
        SetHumidifierNightlightParams {
            on: val.on,
            r: val.r,
            g: val.g,
            b: val.b,
            brightness: val.brightness,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct NotifyHumidifierNightlightParams {
    pub on: bool,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
}

/// Data is offset by 128 with increments of 1%,
/// so 0% is 128, 100% is 228%
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetHumidity(u8);

impl From<TargetHumidity> for u8 {
    fn from(val: TargetHumidity) -> Self {
        val.0
    }
}

impl DecodePacketParam for TargetHumidity {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        self.0.decode_param(data)
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(self.0);
    }
}

impl TargetHumidity {
    pub fn as_percent(&self) -> u8 {
        self.0 & 0x7f
    }

    pub fn into_inner(self) -> u8 {
        self.0
    }

    pub fn from_percent(percent: u8) -> Self {
        Self(percent + 128)
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetHumidifierMode {
    pub mode: u8,
    pub param: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct NotifyHumidifierMode {
    pub mode: u8,
    pub param: u8,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct HumidifierAutoMode {
    pub target_humidity: TargetHumidity,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetSceneCode {
    code: u16,
    scence_param: String,
}

impl SetSceneCode {
    pub fn new(code: u16, scence_param: String) -> Self {
        Self { code, scence_param }
    }

    /// For reference, see:
    /// <https://github.com/egold555/Govee-Reverse-Engineering/issues/11#issuecomment-2565692233>
    /// <https://github.com/AlgoClaw/Govee/blob/main/decoded/explanation>
    fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let bytes = data_encoding::BASE64.decode(self.scence_param.as_bytes())?;

        let mut data = vec![0xa3, 0x00, 0x01, 0x00 /* line count */, 0x02];
        let mut num_lines = 0u8;
        let mut last_line_marker = 1;

        for b in bytes {
            if data.len().is_multiple_of(19) {
                num_lines += 1;

                data.push(0xa3);
                last_line_marker = data.len();

                data.push(num_lines);
            }

            data.push(b);
        }
        // The last line uses 0xff as the indicator, rather than its line number
        data[last_line_marker] = 0xff;
        // back-patch the number of lines into the packet
        data[3] = num_lines + 1;

        // Now apply padding and checksums
        let mut padded = vec![];
        for chunk in data.chunks(19) {
            let mut padded_chunk = chunk.to_vec();
            padded_chunk = finish(padded_chunk);
            padded.append(&mut padded_chunk);
        }

        // and finally encode the scene code as the final packet "line"
        let hi = (self.code >> 8) as u8;
        let lo = (self.code & 0xff) as u8;
        padded.append(&mut finish(vec![0x33, 0x05, 0x04, lo, hi]));
        Ok(padded)
    }

    fn decode(_data: &[u8]) -> anyhow::Result<GoveeBlePacket> {
        anyhow::bail!("SetSceneCode::decode is not implemented");
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct SetDevicePower {
    pub on: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoveeBlePacket {
    Generic(HexBytes),
    #[allow(unused)] // can remove if/when SetSceneCode::decode has an impl
    SetSceneCode(SetSceneCode),
    SetDevicePower(SetDevicePower),
    SetHumidifierNightlight(SetHumidifierNightlightParams),
    NotifyHumidifierMode(NotifyHumidifierMode),
    SetHumidifierMode(SetHumidifierMode),
    NotifyHumidifierAutoMode(HumidifierAutoMode),
    NotifyHumidifierNightlight(NotifyHumidifierNightlightParams),
}

#[derive(Debug)]
pub struct Base64HexBytes(HexBytes);

impl Base64HexBytes {
    pub fn decode_for_sku(&self, sku: &str) -> GoveeBlePacket {
        MGR.decode_for_sku(sku, &self.0 .0)
    }

    pub fn encode_for_sku<T: 'static>(sku: &str, value: &T) -> anyhow::Result<Self> {
        MGR.encode_for_sku(sku, value)
            .map(|bytes| Base64HexBytes(HexBytes(bytes)))
    }

    pub fn base64(&self) -> Vec<String> {
        let mut result = vec![];
        for chunk in self.0 .0.chunks(20) {
            result.push(data_encoding::BASE64.encode(chunk));
        }
        result
    }

    pub fn with_bytes(bytes: Vec<u8>) -> Self {
        Self(HexBytes(finish(bytes)))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0 .0
    }
}

/// Decode the kettle (H7175) on-base frame `AA 17 00 <status> ..` from an
/// IoT status push. Byte 3 is the status, as decoded for the H7170 in
/// upstream wez/govee2mqtt PR #734:
/// * `00` on the base (H7175 sent `AA 17 00 00 00` when put back, 2026-12-06)
/// * `01` heating stopped, out of water (boil-dry); still on the base
/// * `02` lifted off the base (H7175 sent `AA 17 00 02 02` when lifted)
///
/// Any other value returns None.
pub fn decode_kettle_on_base(data: &[u8]) -> Option<bool> {
    match data {
        [0xAA, 0x17, 0x00, 0x00 | 0x01, _, ..] => Some(true),
        [0xAA, 0x17, 0x00, 0x02, _, ..] => Some(false),
        _ => None,
    }
}

/// Out of water (boil-dry) from the same `AA 17 00 <status>` frame:
/// status `01` until the kettle is lifted (`02`) or reports `00`.
pub fn decode_kettle_out_of_water(data: &[u8]) -> Option<bool> {
    match data {
        [0xAA, 0x17, 0x00, 0x01, _, ..] => Some(true),
        [0xAA, 0x17, 0x00, 0x00 | 0x02, _, ..] => Some(false),
        _ => None,
    }
}

/// The H7175 reports its sound setting as AA 1F 06 followed by 0 or 1.
pub fn decode_kettle_sound(data: &[u8]) -> Option<bool> {
    match data {
        [0xAA, 0x1F, 0x06, enabled @ (0x00 | 0x01), ..]
            if data.len() == 20 && calculate_checksum(data) == 0 =>
        {
            Some(*enabled == 1)
        }
        _ => None,
    }
}

pub fn kettle_sound_command(enabled: bool) -> Base64HexBytes {
    Base64HexBytes::with_bytes(vec![0x33, 0x1F, 0x06, u8::from(enabled)])
}

/// Kettle heating state from the status form of `AA 19 <state> 00 ..`
/// (upstream PR #734, H7170): 00 idle, 01 heating, 02 target reached and
/// keeping warm. The H7175 also sends 06 while a scheduled start is set
/// (2026-12-06). Longer `AA 19` pushes with a non-zero tail are not the
/// status form and return None, as do unknown states.
pub fn decode_kettle_heating_state(data: &[u8]) -> Option<u8> {
    match data {
        [0xAA, 0x19, state @ (0x00 | 0x01 | 0x02 | 0x06), rest @ .., _checksum]
            if rest.iter().all(|b| *b == 0) =>
        {
            Some(*state)
        }
        _ => None,
    }
}

pub fn kettle_heating_state_label(state: u8) -> Option<&'static str> {
    match state {
        0x00 => Some("Idle"),
        0x01 => Some("Heating"),
        0x02 => Some("Keeping warm"),
        0x06 => Some("Scheduled"),
        _ => None,
    }
}

/// Kettle keep-warm frame `AA 22 <enabled> 00 <total> <remaining> ..`
/// (upstream PR #734, H7170). Returns (enabled, total, remaining) minutes.
/// The H7175 also echoes the app's write as `3A 22 ..` in a `multiSync`
/// push: turning keep warm on at 16:11 on 2026-12-06 arrived only as
/// `3A 22 01 00 1E 1E`, and turning it off as `AA 22 00 00 1E 1E`.
pub fn decode_kettle_keep_warm(data: &[u8]) -> Option<(bool, u8, u8)> {
    match data {
        [0xAA | 0x3A, 0x22, enabled @ (0x00 | 0x01), 0x00, total, remaining, ..] => {
            Some((*enabled == 1, *total, *remaining))
        }
        _ => None,
    }
}

/// Kettle scheduled start `AA 23 <enabled> <minutes hi> <minutes lo> <id x4> ..`
/// (H7175, 2026-12-06): minutes from now until the start, plus four bytes
/// that differ per schedule. Set at 16:13:17 for 21:12 gave
/// `AA 23 01 01 2C 6B 16 40 6E` (300 minutes); cancelling sent the same
/// with enabled 00. Returns (enabled, minutes, id).
pub fn decode_kettle_schedule(data: &[u8]) -> Option<(bool, u16, [u8; 4])> {
    match data {
        [0xAA, 0x23, enabled @ (0x00 | 0x01), hi, lo, a, b, c, d, ..] => Some((
            *enabled == 1,
            u16::from_be_bytes([*hi, *lo]),
            [*a, *b, *c, *d],
        )),
        _ => None,
    }
}

pub fn is_kettle_on_base_frame(data: &[u8]) -> bool {
    data.starts_with(&[0xAA, 0x17])
}

impl<'de> Deserialize<'de> for Base64HexBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, <D as Deserializer<'de>>::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error as _;
        let encoded = String::deserialize(deserializer)?;
        let decoded = data_encoding::BASE64
            .decode(encoded.as_ref())
            .map_err(|e| D::Error::custom(format!("{e:#}")))?;
        Ok(Self(HexBytes(decoded)))
    }
}

fn calculate_checksum(data: &[u8]) -> u8 {
    let mut checksum: u8 = 0;
    for &b in data {
        checksum ^= b;
    }
    checksum
}

fn finish(mut data: Vec<u8>) -> Vec<u8> {
    let checksum = calculate_checksum(&data);
    data.resize(19, 0);
    data.push(checksum);
    data
}

impl DecodePacketParam for bool {
    fn decode_param<'a>(&mut self, data: &'a [u8]) -> anyhow::Result<&'a [u8]> {
        let mut byte = 0u8;
        let remain = byte.decode_param(data)?;
        *self = itob(&byte);
        Ok(remain)
    }

    fn encode_param(&self, target: &mut Vec<u8>) {
        target.push(btoi(*self));
    }
}

fn btoi(on: bool) -> u8 {
    if on {
        1
    } else {
        0
    }
}

fn itob(i: &u8) -> bool {
    *i != 0
}

impl GoveeBlePacket {}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn packet_manager() {
        assert_eq!(
            MGR.decode_for_sku(
                "H7160",
                &[0x33, 0x05, 0x01, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23]
            ),
            GoveeBlePacket::SetHumidifierMode(SetHumidifierMode {
                mode: 1,
                param: 0x20
            })
        );

        assert_eq!(
            MGR.encode_for_sku(
                "H7160",
                &SetHumidifierMode {
                    mode: 1,
                    param: 0x20
                }
            )
            .unwrap(),
            vec![0x33, 0x05, 0x01, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23]
        );
    }

    fn round_trip<T: 'static + std::fmt::Debug>(sku: &str, value: &T, expect: GoveeBlePacket) {
        let bytes = Base64HexBytes::encode_for_sku(sku, value).unwrap();
        let decoded = bytes.decode_for_sku(sku);
        assert_eq!(decoded, expect);
    }

    #[test]
    fn basic_round_trip() {
        round_trip(
            "Generic:Light",
            &SetDevicePower { on: true },
            GoveeBlePacket::SetDevicePower(SetDevicePower { on: true }),
        );
        round_trip(
            "H7160",
            &SetHumidifierNightlightParams {
                on: true,
                r: 255,
                g: 69,
                b: 42,
                brightness: 100,
            },
            GoveeBlePacket::SetHumidifierNightlight(SetHumidifierNightlightParams {
                on: true,
                r: 255,
                g: 69,
                b: 42,
                brightness: 100,
            }),
        );
    }

    #[test]
    fn scene_command() {
        const FOREST_SCENCE_PARAM: &str = "AyYAAQAKAgH/GQG0CgoCyBQF//8AAP//////AP//lP8AFAGWAAAAACMAAg8FAgH/FAH7AAAB+goEBP8AtP8AR///4/8AAAAAAAAAABoAAAABAgH/BQHIFBQC7hQBAP8AAAAAAAAAAA==";
        const FOREST_SCENE_CODE: u16 = 212;

        let command = SetSceneCode::new(FOREST_SCENE_CODE, FOREST_SCENCE_PARAM.to_string());

        let padded = command.encode().unwrap();

        println!("data is:");
        let mut hex = String::new();
        for (idx, b) in padded.iter().enumerate() {
            if idx % 20 == 0 && !hex.is_empty() {
                hex.push('\n');
            } else if !hex.is_empty() {
                hex.push(' ');
            }
            hex.push_str(&format!("{b:02x}"));
        }
        println!("{hex}");

        k9::snapshot!(
            hex,
            "
a3 00 01 07 02 03 26 00 01 00 0a 02 01 ff 19 01 b4 0a 0a d9
a3 01 02 c8 14 05 ff ff 00 00 ff ff ff ff ff 00 ff ff 94 12
a3 02 ff 00 14 01 96 00 00 00 00 23 00 02 0f 05 02 01 ff 0a
a3 03 14 01 fb 00 00 01 fa 0a 04 04 ff 00 b4 ff 00 47 ff b3
a3 04 ff e3 ff 00 00 00 00 00 00 00 00 1a 00 00 00 01 02 5d
a3 05 01 ff 05 01 c8 14 14 02 ee 14 01 00 ff 00 00 00 00 92
a3 ff 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 5c
33 05 04 d4 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 e6
"
        );
    }
}

#[cfg(test)]
mod kettle_on_base_test {
    use super::*;

    fn frame(b64: &str) -> Vec<u8> {
        data_encoding::BASE64.decode(b64.as_bytes()).unwrap()
    }

    #[test]
    fn kettle_sound_reports_and_commands() {
        assert_eq!(
            decode_kettle_sound(&frame("qh8GAAAAAAAAAAAAAAAAAAAAALM=")),
            Some(false)
        );
        assert_eq!(
            decode_kettle_sound(&frame("qh8GAQAAAAAAAAAAAAAAAAAAALI=")),
            Some(true)
        );
        assert_eq!(
            decode_kettle_sound(&frame("qh8IAQAAAAAAAAAAAAAAAAAAALw=")),
            None
        );
        assert_eq!(decode_kettle_sound(&[0xAA, 0x1F, 0x06, 0x01]), None);
        let mut corrupt = frame("qh8GAQAAAAAAAAAAAAAAAAAAALI=");
        corrupt[3] = 0;
        assert_eq!(decode_kettle_sound(&corrupt), None);
        let on = kettle_sound_command(true);
        assert_eq!(
            on.as_bytes(),
            &[0x33, 0x1F, 0x06, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2B]
        );
        assert_eq!(kettle_sound_command(false).as_bytes()[3], 0);
        assert_eq!(kettle_sound_command(false).as_bytes()[19], 0x2A);
    }

    #[test]
    fn kettle_on_base() {
        // Captured from a real H7175: lifted, then put back
        assert_eq!(
            decode_kettle_on_base(&frame("qhcAAgIAAAAAAAAAAAAAAAAAAL0=")),
            Some(false)
        );
        assert_eq!(
            decode_kettle_on_base(&frame("qhcAAAAAAAAAAAAAAAAAAAAAAL0=")),
            Some(true)
        );
        // Other frames are not the on-base flag
        assert_eq!(
            decode_kettle_on_base(&frame("qhABIygBAAAAAAAAAAAAAAAAALE=")),
            None
        );
        assert_eq!(decode_kettle_on_base(&[0xAA, 0x17]), None);
        assert_eq!(decode_kettle_on_base(&[0xAA, 0x17, 0x00, 0x00]), None);
        // Boil-dry (upstream PR #734, H7170 capture) is still on the base
        assert_eq!(
            decode_kettle_on_base(&frame("qhcAAQAAAAAAAAAAAAAAAAAAALw=")),
            Some(true)
        );
        // H7170 lifted frame has 00 in byte 4: byte 3 is the status
        assert_eq!(
            decode_kettle_on_base(&frame("qhcAAgAAAAAAAAAAAAAAAAAAAL8=")),
            Some(false)
        );
        // Unknown status values are not trusted either way
        assert_eq!(decode_kettle_on_base(&[0xAA, 0x17, 0x00, 0x03, 0x00]), None);
        assert_eq!(decode_kettle_on_base(&[0xAA, 0x17, 0x01, 0x00, 0x00]), None);
        assert!(is_kettle_on_base_frame(&[0xAA, 0x17, 0x00]));
        // Heating state: captured H7175 idle, H7170 heating/keeping warm
        assert_eq!(
            decode_kettle_heating_state(&frame("qhkAAAAAAAAAAAAAAAAAAAAAALM=")),
            Some(0)
        );
        assert_eq!(
            decode_kettle_heating_state(&frame("qhkBAAAAAAAAAAAAAAAAAAAAALI=")),
            Some(1)
        );
        assert_eq!(
            decode_kettle_heating_state(&frame("qhkCAAAAAAAAAAAAAAAAAAAAALE=")),
            Some(2)
        );
        // The longer push form is not the status form
        assert_eq!(
            decode_kettle_heating_state(&frame("qhkENToyNjoxAAAAWHABEJx6AGg=")),
            None
        );
        assert_eq!(kettle_heating_state_label(2), Some("Keeping warm"));
        assert_eq!(kettle_heating_state_label(7), None);
        // Keep warm: H7175 (off, 30 min) and H7170 (on, 120 total, 98 left)
        assert_eq!(
            decode_kettle_keep_warm(&frame("qiIAAB4eAAAAAAAAAAAAAAAAAIg=")),
            Some((false, 30, 30))
        );
        assert_eq!(
            decode_kettle_keep_warm(&frame("qiIBAHhiAAAAAAAAAAAAAAAAAJM=")),
            Some((true, 120, 98))
        );
        // H7175 app write echo (multiSync), keep warm turned on
        assert_eq!(
            decode_kettle_keep_warm(&frame("OiIBAB4eAAAAAAAAAAAAAAAAABk=")),
            Some((true, 30, 30))
        );
        assert_eq!(decode_kettle_keep_warm(&[0xAA, 0x22, 0x00]), None);
        // Scheduled start: set, then cancelled (H7175 captures)
        assert_eq!(
            decode_kettle_heating_state(&frame("qhkGAAAAAAAAAAAAAAAAAAAAALU=")),
            Some(6)
        );
        assert_eq!(kettle_heating_state_label(6), Some("Scheduled"));
        assert_eq!(
            decode_kettle_schedule(&frame("qiMBASxrFkBuAAAAAAAAAAAAAPY=")),
            Some((true, 300, [0x6B, 0x16, 0x40, 0x6E]))
        );
        assert_eq!(
            decode_kettle_schedule(&frame("qiMAASxrFkBuAAAAAAAAAAAAAPc=")),
            Some((false, 300, [0x6B, 0x16, 0x40, 0x6E]))
        );
        assert_eq!(
            decode_kettle_schedule(&frame("qiMBAO9rFjISAAAAAAAAAAAAADo=")),
            Some((true, 239, [0x6B, 0x16, 0x32, 0x12]))
        );
        assert_eq!(
            decode_kettle_schedule(&frame("qiMAAAAAAAAAAAAAAAAAAAAAAIk=")),
            Some((false, 0, [0, 0, 0, 0]))
        );
        assert_eq!(decode_kettle_schedule(&[0xAA, 0x23, 0x01, 0x01]), None);
        // Out of water: only status 01
        assert_eq!(
            decode_kettle_out_of_water(&frame("qhcAAQAAAAAAAAAAAAAAAAAAALw=")),
            Some(true)
        );
        assert_eq!(
            decode_kettle_out_of_water(&frame("qhcAAAAAAAAAAAAAAAAAAAAAAL0=")),
            Some(false)
        );
        assert_eq!(
            decode_kettle_out_of_water(&frame("qhcAAgIAAAAAAAAAAAAAAAAAAL0=")),
            Some(false)
        );
        assert_eq!(
            decode_kettle_out_of_water(&[0xAA, 0x17, 0x00, 0x03, 0x00]),
            None
        );
        assert!(!is_kettle_on_base_frame(&[0xAA, 0x10, 0x01]));
    }
}
