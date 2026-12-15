//! LaunchSpec JSON formatting and encrypted Base64 encoding matching `launchspec.c` and
//! `streamconnection.c`.

use crate::rpcrypt::RpCrypt;
use crate::rpcrypt::gkcrypt::HANDSHAKE_KEY_SIZE;
use crate::types::{Codec, Target, base64_encode};
use core::fmt::Write as _;

/// Standard resolution ladder for PS5 adaptive resolution step-down.
const ADAPTIVE_LADDER: [(u32, u32); 5] = [
    (3840, 2160),
    (1920, 1080),
    (1280, 720),
    (960, 540),
    (640, 360),
];

/// Parameters serialized into the `launch_spec` field of the Takion `BigPayload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub target: Target,
    pub mtu: u32,
    pub rtt: u32,
    pub handshake_key: [u8; HANDSHAKE_KEY_SIZE],
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub codec: Codec,
    pub bw_kbps_sent: u32,
    /// PS5 only: offer one lower standard resolution with score 5 after the requested resolution.
    pub adaptive_resolutions: bool,
}

impl LaunchSpec {
    /// Formats the LaunchSpec JSON string identically to `chiaki_launchspec_format`.
    pub fn format_json(&self) -> String {
        let handshake_key_b64 = base64_encode(&self.handshake_key);

        let mut resolutions = String::with_capacity(160);
        let _ = write!(
            resolutions,
            "{{\"resolution\":{{\"width\":{},\"height\":{}}},\"maxFps\":{},\"score\":10}}",
            self.width, self.height, self.max_fps
        );
        if self.adaptive_resolutions && self.target.is_ps5() {
            for pair in ADAPTIVE_LADDER.windows(2) {
                if pair[0] == (self.width, self.height) {
                    let (next_w, next_h) = pair[1];
                    let _ = write!(
                        resolutions,
                        ",{{\"resolution\":{{\"width\":{},\"height\":{}}},\"maxFps\":{},\"score\":5}}",
                        next_w, next_h, self.max_fps
                    );
                    break;
                }
            }
        }

        let (extra_adaptive, extra_codec, extra_range) = if self.target.is_ps5() {
            (
                ",\"adaptiveStreamMode\": \"resize\"",
                if self.codec.is_h265() {
                    "\"videoCodec\":\"hevc\","
                } else {
                    "\"videoCodec\":\"avc\","
                },
                if self.codec.is_hdr() {
                    "\"dynamicRange\":\"HDR\","
                } else {
                    "\"dynamicRange\":\"SDR\","
                },
            )
        } else {
            ("", "", "")
        };

        let mut out = String::with_capacity(896);
        let _ = write!(
            out,
            "{{\
\"sessionId\":\"sessionId4321\",\
\"streamResolutions\":[{resolutions}],\
\"network\":{{\
\"bwKbpsSent\":{bw},\
\"bwLoss\":0.001000,\
\"mtu\":{mtu},\
\"rtt\":{rtt},\
\"ports\":[53,2053]\
}},\
\"slotId\":1,\
\"appSpecification\":{{\
\"minFps\":30,\
\"minBandwidth\":0,\
\"extTitleId\":\"ps3\",\
\"version\":1,\
\"timeLimit\":1,\
\"startTimeout\":100,\
\"afkTimeout\":100,\
\"afkTimeoutDisconnect\":100\
}},\
\"konan\":{{\
\"ps3AccessToken\":\"accessToken\",\
\"ps3RefreshToken\":\"refreshToken\"\
}},\"requestGameSpecification\":{{\
\"model\":\"bravia_tv\",\
\"platform\":\"android\",\
\"audioChannels\":\"5.1\",\
\"language\":\"sp\",\
\"acceptButton\":\"X\",\
\"connectedControllers\":[\"xinput\",\"ds3\",\"ds4\"],\
\"yuvCoefficient\":\"bt601\",\
\"videoEncoderProfile\":\"hw4.1\",\
\"audioEncoderProfile\":\"audio1\"{extra_adaptive}\
}},\
\"userProfile\":{{\
\"onlineId\":\"psnId\",\
\"npId\":\"npId\",\
\"region\":\"US\",\
\"languagesUsed\":[\"en\",\"jp\"]\
}},\
{extra_codec}{extra_range}\"handshakeKey\":\"{handshake_key_b64}\"}}",
            bw = self.bw_kbps_sent,
            mtu = self.mtu,
            rtt = self.rtt,
        );
        out
    }

    /// Formats, encrypts, and Base64-encodes the LaunchSpec exactly as `streamconnection.c` does
    /// for `BigPayload::launch_spec`: appends the trailing NUL byte, generates the AES-CFB128
    /// keystream of all-zero bytes with `rpcrypt` counter `0`, XORs with `json || 0x00`, and
    /// Base64-encodes the result.
    pub fn format_encrypted_base64(&self, rpcrypt: &RpCrypt) -> String {
        let json = self.format_json();
        let len = json.len() + 1;
        let mut keystream = vec![0u8; len];
        rpcrypt.encrypt_in_place(0, &mut keystream);
        for (ks, &b) in keystream.iter_mut().zip(json.as_bytes().iter()) {
            *ks ^= b;
        }
        // Final byte XOR 0x00 is unchanged (the trailing NUL).
        base64_encode(&keystream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps5_adaptive_ladder_and_ps4_omission() {
        let mut spec = LaunchSpec {
            target: Target::Ps5_1,
            mtu: 1454,
            rtt: 12,
            handshake_key: [0x11; HANDSHAKE_KEY_SIZE],
            width: 1920,
            height: 1080,
            max_fps: 60,
            codec: Codec::H265Hdr,
            bw_kbps_sent: 15000,
            adaptive_resolutions: true,
        };
        let json = spec.format_json();
        assert!(json.contains("\"adaptiveStreamMode\": \"resize\""));
        assert!(json.contains("\"videoCodec\":\"hevc\","));
        assert!(json.contains("\"dynamicRange\":\"HDR\","));
        assert!(json.contains("{\"resolution\":{\"width\":1280,\"height\":720},\"maxFps\":60,\"score\":5}"));

        spec.target = Target::Ps4_10;
        let json_ps4 = spec.format_json();
        assert!(!json_ps4.contains("adaptiveStreamMode"));
        assert!(!json_ps4.contains("videoCodec"));
        assert!(!json_ps4.contains("score\":5"));
    }
}
