//! Framing over an exchange, and the `Hello` handshake (§5.1, §5.5).
//!
//! Each message on a QUIC stream ("exchange") is one frame:
//!
//! ```text
//!   tag  varint   (type << 1) | z     z = 1: body is zstd-compressed
//!   len  varint   body length
//!   body          protobuf message
//! ```
//!
//! `tag` and `len` are LEB128 varints of at most 10 bytes; a body is at most
//! 1 MiB after decompression (§5.2). Rucio sends bodies uncompressed (`z = 0`),
//! but a peer may set the `z` bit, and such a body is zstd-decompressed on read.

use prost::Message;
use quinn::{Connection, RecvStream, SendStream};

use crate::message::{Hello, msg_type};

/// Largest frame body, after decompression (§5.2).
pub const MAX_FRAME_BODY: usize = 1024 * 1024;

/// What can go wrong reading or writing a frame or running the `Hello` exchange.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The QUIC connection failed.
    #[error("connection: {0}")]
    Connection(#[from] quinn::ConnectionError),
    /// Writing to the stream failed.
    #[error("write: {0}")]
    Write(#[from] quinn::WriteError),
    /// Reading an exact number of bytes failed (stream ended or reset).
    #[error("read: {0}")]
    Read(#[from] quinn::ReadExactError),
    /// The send side was already closed.
    #[error("stream closed")]
    Closed(#[from] quinn::ClosedStream),
    /// A protobuf body did not parse.
    #[error("decode: {0}")]
    Decode(#[from] prost::DecodeError),
    /// A `tag` or `len` varint exceeded 10 bytes (§5.1).
    #[error("varint too long")]
    VarintTooLong,
    /// A `len` above 1 MiB: an unparseable header (§5.2).
    #[error("frame body too large")]
    TooLarge,
    /// A compressed frame body did not decompress, or exceeded 1 MiB (§5.2).
    #[error("decompress: {0}")]
    Decompress(#[from] std::io::Error),
    /// A frame of an unexpected type arrived where another was required.
    #[error("unexpected frame type {0}")]
    UnexpectedType(u64),
}

fn write_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

async fn read_varint(recv: &mut RecvStream) -> Result<u64, FrameError> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let mut byte = [0u8; 1];
        recv.read_exact(&mut byte).await?;
        result |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(FrameError::VarintTooLong)
}

/// A frame read off an exchange.
pub struct Frame {
    /// The message type number (§5.1 table).
    pub type_num: u64,
    /// Whether the body is zstd-compressed (`z` bit).
    pub compressed: bool,
    /// The protobuf body.
    pub body: Vec<u8>,
}

/// Write one uncompressed frame (`z = 0`) carrying `body` of type `type_num`.
pub async fn write_frame(
    send: &mut SendStream,
    type_num: u64,
    body: &[u8],
) -> Result<(), FrameError> {
    let mut out = Vec::with_capacity(body.len() + 20);
    write_varint(type_num << 1, &mut out); // z = 0
    write_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    send.write_all(&out).await?;
    Ok(())
}

/// Read one frame. Rejects a `len` above 1 MiB (§5.2).
pub async fn read_frame(recv: &mut RecvStream) -> Result<Frame, FrameError> {
    let tag = read_varint(recv).await?;
    let len = read_varint(recv).await?;
    if len as usize > MAX_FRAME_BODY {
        return Err(FrameError::TooLarge);
    }
    let mut body = vec![0u8; len as usize];
    recv.read_exact(&mut body).await?;
    Ok(Frame {
        type_num: tag >> 1,
        compressed: tag & 1 == 1,
        body,
    })
}

/// Decode a frame's body as `M`, zstd-decompressing it first if the `z` bit is set
/// (§5.1). A decompressed body above 1 MiB is rejected (§5.2).
fn decode_body<M: Message + Default>(frame: &Frame) -> Result<M, FrameError> {
    if frame.compressed {
        let body = crate::compress::decompress(&frame.body, MAX_FRAME_BODY)?;
        Ok(M::decode(body.as_slice())?)
    } else {
        Ok(M::decode(frame.body.as_slice())?)
    }
}

/// Run the `Hello` exchange as the **initiator** (§5.5): open the first exchange,
/// send our `Hello`, half-close, and read the peer's `Hello` answer.
pub async fn initiator_hello(conn: &Connection, ours: &Hello) -> Result<Hello, FrameError> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, msg_type::HELLO, &ours.encode_to_vec()).await?;
    send.finish()?;
    let frame = read_frame(&mut recv).await?;
    if frame.type_num != msg_type::HELLO {
        return Err(FrameError::UnexpectedType(frame.type_num));
    }
    decode_body(&frame)
}

/// Run the `Hello` exchange as the **responder** (§5.5): accept the first
/// exchange, read the peer's `Hello`, answer with ours, and close.
pub async fn responder_hello(conn: &Connection, ours: &Hello) -> Result<Hello, FrameError> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let frame = read_frame(&mut recv).await?;
    if frame.type_num != msg_type::HELLO {
        return Err(FrameError::UnexpectedType(frame.type_num));
    }
    let peer = decode_body(&frame)?;
    write_frame(&mut send, msg_type::HELLO, &ours.encode_to_vec()).await?;
    send.finish()?;
    Ok(peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::caps;
    use crate::transport::testsupport::connected_pair;

    #[tokio::test]
    async fn two_nodes_exchange_hello() {
        let pair = connected_pair().await;

        let client_hello = Hello {
            caps: caps::ROUTER | caps::ED2K,
            agent: "rucio-ed3k/client".into(),
            ..Default::default()
        };
        let server_hello = Hello {
            caps: caps::INDEX,
            agent: "rucio-ed3k/server".into(),
            ..Default::default()
        };

        let server_conn = pair.server_conn.clone();
        let sh = server_hello.clone();
        let server_task =
            tokio::spawn(async move { responder_hello(&server_conn, &sh).await.unwrap() });

        let from_server = initiator_hello(&pair.client_conn, &client_hello)
            .await
            .unwrap();
        let from_client = server_task.await.unwrap();

        // Each side read exactly what the other sent.
        assert_eq!(from_server.agent, "rucio-ed3k/server");
        assert_eq!(from_server.caps, caps::INDEX);
        assert_eq!(from_client.agent, "rucio-ed3k/client");
        assert_eq!(from_client.caps, caps::ROUTER | caps::ED2K);
    }
}
