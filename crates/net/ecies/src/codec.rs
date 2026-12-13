//! This contains the main codec for `RLPx` ECIES messages

use crate::{
    algorithm::{FrameSizeWidth, ECIES},
    ECIESError, ECIESErrorImpl, EgressECIESValue, IngressECIESValue,
};
use alloy_primitives::{bytes::BytesMut, B512 as PeerId};
use secp256k1::SecretKey;
use std::{fmt::Debug, io};
use tokio_util::codec::{Decoder, Encoder};
use tracing::{instrument, trace};

/// The max size that the initial handshake packet can be. Currently 2KiB.
const MAX_INITIAL_HANDSHAKE_SIZE: usize = 2048;

/// The largest frame body the standard 24-bit size field of an `RLPx` frame header can describe.
pub(crate) const MAX_FRAME_SIZE: usize = FrameSizeWidth::Standard.max_frame_size();

/// Tokio codec for ECIES
#[derive(Debug)]
pub struct ECIESCodec {
    ecies: ECIES,
    state: ECIESState,
    max_frame_size: usize,
}

/// Current ECIES state of a connection
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ECIESState {
    /// The first stage of the ECIES handshake, where each side of the connection sends an auth
    /// message containing the ephemeral public key, signature of the public key, nonce, and other
    /// metadata.
    Auth,

    /// The second stage of the ECIES handshake, where each side of the connection sends an ack
    /// message containing the nonce and other metadata.
    Ack,

    /// This is the same as the [`ECIESState::Header`] stage, but occurs only after the first
    /// [`ECIESState::Ack`] message. This is so that the initial handshake message can be properly
    /// validated.
    InitialHeader,

    /// The third stage of the ECIES handshake, where header is parsed, message integrity checks
    /// performed, and message is decrypted.
    Header,

    /// The final stage, where the ECIES message is actually read and returned by the ECIES codec.
    Body,
}

impl ECIESCodec {
    /// Create a new server codec using the given secret key
    pub(crate) fn new_server(secret_key: SecretKey) -> Result<Self, ECIESError> {
        Ok(Self {
            ecies: ECIES::new_server(secret_key)?,
            state: ECIESState::Auth,
            max_frame_size: MAX_FRAME_SIZE,
        })
    }

    /// Create a new client codec using the given secret key and the server's public id
    pub(crate) fn new_client(secret_key: SecretKey, remote_id: PeerId) -> Result<Self, ECIESError> {
        Ok(Self {
            ecies: ECIES::new_client(secret_key, remote_id)?,
            state: ECIESState::Auth,
            max_frame_size: MAX_FRAME_SIZE,
        })
    }

    /// Sets the maximum frame body size, clamped to the most a frame header of the current
    /// [`FrameSizeWidth`] can describe.
    ///
    /// The limit applies to every frame sent and to every frame received after the first, which
    /// is capped at [`MAX_INITIAL_HANDSHAKE_SIZE`] instead.
    pub(crate) const fn set_max_frame_size(&mut self, max_frame_size: usize) {
        let limit = self.ecies.frame_size_width().max_frame_size();
        self.max_frame_size = if max_frame_size < limit { max_frame_size } else { limit };
    }

    /// Sets the width of the `frame-size` field in frame headers, and lowers the maximum frame body
    /// size to what the field can describe.
    pub(crate) const fn set_frame_size_width(&mut self, width: FrameSizeWidth) {
        self.ecies.set_frame_size_width(width);
        self.set_max_frame_size(self.max_frame_size);
    }
}

impl Decoder for ECIESCodec {
    type Item = IngressECIESValue;
    type Error = ECIESError;

    #[instrument(level = "trace", target = "net::ecies", skip_all, fields(peer=?self.ecies.remote_id, state=?self.state))]
    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        loop {
            match self.state {
                ECIESState::Auth => {
                    trace!("parsing auth");
                    if buf.len() < 2 {
                        return Ok(None)
                    }

                    let payload_size = u16::from_be_bytes([buf[0], buf[1]]) as usize;
                    let total_size = payload_size + 2;

                    if buf.len() < total_size {
                        trace!("current len {}, need {}", buf.len(), total_size);
                        return Ok(None)
                    }

                    self.ecies.read_auth(&mut buf.split_to(total_size))?;

                    self.state = ECIESState::InitialHeader;
                    return Ok(Some(IngressECIESValue::AuthReceive(self.ecies.remote_id())))
                }
                ECIESState::Ack => {
                    trace!("parsing ack with len {}", buf.len());
                    if buf.len() < 2 {
                        return Ok(None)
                    }

                    let payload_size = u16::from_be_bytes([buf[0], buf[1]]) as usize;
                    let total_size = payload_size + 2;

                    if buf.len() < total_size {
                        trace!("current len {}, need {}", buf.len(), total_size);
                        return Ok(None)
                    }

                    self.ecies.read_ack(&mut buf.split_to(total_size))?;

                    self.state = ECIESState::InitialHeader;
                    return Ok(Some(IngressECIESValue::Ack))
                }
                ECIESState::InitialHeader => {
                    if buf.len() < ECIES::header_len() {
                        trace!("current len {}, need {}", buf.len(), ECIES::header_len());
                        return Ok(None)
                    }

                    let body_size =
                        self.ecies.read_header(&mut buf.split_to(ECIES::header_len()))?;

                    if body_size > MAX_INITIAL_HANDSHAKE_SIZE {
                        trace!(?body_size, max=?MAX_INITIAL_HANDSHAKE_SIZE, "Body exceeds max initial handshake size");
                        return Err(ECIESErrorImpl::InitialHeaderBodyTooLarge {
                            body_size,
                            max_body_size: MAX_INITIAL_HANDSHAKE_SIZE,
                        }
                        .into())
                    }

                    self.state = ECIESState::Body;
                }
                ECIESState::Header => {
                    if buf.len() < ECIES::header_len() {
                        trace!("current len {}, need {}", buf.len(), ECIES::header_len());
                        return Ok(None)
                    }

                    let body_size =
                        self.ecies.read_header(&mut buf.split_to(ECIES::header_len()))?;

                    let max_size = self.max_frame_size;
                    if body_size > max_size {
                        trace!(?body_size, max=?max_size, "Body exceeds max frame size");
                        return Err(
                            ECIESErrorImpl::FrameTooLarge { size: body_size, max_size }.into()
                        )
                    }

                    self.state = ECIESState::Body;
                }
                ECIESState::Body => {
                    if buf.len() < self.ecies.body_len() {
                        return Ok(None)
                    }

                    let mut data = buf.split_to(self.ecies.body_len());
                    let body_len = {
                        let body = self.ecies.read_body(&mut data)?;
                        body.len()
                    };
                    data.truncate(body_len);

                    self.state = ECIESState::Header;
                    return Ok(Some(IngressECIESValue::Message(data)))
                }
            }
        }
    }
}

impl Encoder<EgressECIESValue> for ECIESCodec {
    type Error = io::Error;

    #[instrument(level = "trace", target = "net::ecies", skip(self, buf), fields(peer=?self.ecies.remote_id, state=?self.state))]
    fn encode(&mut self, item: EgressECIESValue, buf: &mut BytesMut) -> Result<(), Self::Error> {
        match item {
            EgressECIESValue::Auth => {
                self.state = ECIESState::Ack;
                self.ecies.write_auth(buf);
            }
            EgressECIESValue::Ack => {
                self.state = ECIESState::InitialHeader;
                self.ecies.write_ack(buf);
            }
            EgressECIESValue::Message(data) => {
                let max_size = self.max_frame_size;
                if data.len() > max_size {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        ECIESError::from(ECIESErrorImpl::FrameTooLarge {
                            size: data.len(),
                            max_size,
                        }),
                    ))
                }
                self.ecies.write_header(buf, data.len());
                self.ecies.write_body(buf, &data);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_size_width_clamps_max_frame_size() {
        let mut codec = ECIESCodec::new_server(SecretKey::new(&mut rand::rng())).unwrap();
        codec.set_frame_size_width(FrameSizeWidth::Wide);
        assert_eq!(codec.max_frame_size, MAX_FRAME_SIZE);

        codec.set_max_frame_size(usize::MAX);
        assert_eq!(codec.max_frame_size, FrameSizeWidth::Wide.max_frame_size());

        codec.set_frame_size_width(FrameSizeWidth::Standard);
        assert_eq!(codec.max_frame_size, MAX_FRAME_SIZE);
    }
}
