//! Opus to PCM (`chiaki_opus_decoder`): one decoder per audio header, each frame decoded to
//! interleaved int16 at the header's rate; a lost frame (`None`) is concealed by the decoder.

use oviora_proto::audio_receiver::AudioHeader;

/// Decodes the console's Opus frames.
pub struct OpusPcmDecoder {
    channels: u32,
    rate: u32,
    frame_size: usize,
    #[cfg(feature = "opus")]
    decoder: opus::Decoder,
    #[cfg(feature = "opus")]
    pcm: Vec<i16>,
}

impl OpusPcmDecoder {
    /// A decoder for `header` (`chiaki_opus_decoder_header`); `None` when libopus refuses it or
    /// the crate was built without the `opus` feature.
    pub fn new(header: &AudioHeader) -> Option<Self> {
        let channels = u32::from(header.channels);
        let rate = header.rate;
        let frame_size = header.frame_size as usize;
        #[cfg(feature = "opus")]
        {
            let ch = match channels {
                1 => opus::Channels::Mono,
                2 => opus::Channels::Stereo,
                _ => return None,
            };
            let decoder = opus::Decoder::new(rate, ch).ok()?;
            Some(Self {
                channels,
                rate,
                frame_size,
                decoder,
                pcm: vec![0; frame_size * channels as usize],
            })
        }
        #[cfg(not(feature = "opus"))]
        {
            let _ = (channels, rate, frame_size);
            None
        }
    }

    #[inline]
    pub const fn channels(&self) -> u32 {
        self.channels
    }

    #[inline]
    pub const fn rate(&self) -> u32 {
        self.rate
    }

    /// Samples per channel of one frame.
    #[inline]
    pub const fn frame_size(&self) -> usize {
        self.frame_size
    }

    /// Decodes one frame (`None`: conceal a lost one); the PCM is interleaved, `samples * channels`
    /// long. Errors give `None`, as C logs and drops them.
    pub fn decode(&mut self, frame: Option<&[u8]>) -> Option<&[i16]> {
        #[cfg(feature = "opus")]
        {
            let input = frame.unwrap_or(&[]);
            let n = self.decoder.decode(input, &mut self.pcm, false).ok()?;
            if n < 1 {
                return None;
            }
            Some(&self.pcm[..n * self.channels as usize])
        }
        #[cfg(not(feature = "opus"))]
        {
            let _ = frame;
            None
        }
    }
}
