//! Native-messaging framing: 4-byte little-endian length prefix +
//! UTF-8 JSON, both directions.
//!
//! Stdout carries frames only; every log line goes to stderr (wired
//! in `main`). A clean EOF at a frame boundary is `Ok(None)`; a
//! partial header or payload is a truncation error because the
//! stream can no longer be resynchronized.

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Chrome/Chromium native-messaging ceiling for one message.
pub const MAX_FRAME_BYTES: u32 = 1_048_576;

/// Framing failures on the extension pipe.
#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("native messaging pipe I/O failed")]
    Io(#[source] std::io::Error),
    #[error("native messaging stream ended mid-frame")]
    Truncated,
    #[error("native messaging frame is not valid UTF-8")]
    InvalidUtf8(#[source] std::string::FromUtf8Error),
    #[error("native messaging frame length {0} exceeds the maximum")]
    FrameTooLarge(u32),
}

/// Fill `buf` fully; `Ok(Some(()))` on a full read, `Ok(None)` only for
/// a clean EOF before the first byte, `Err(Truncated)` for a partial
/// fill followed by EOF.
async fn read_exact_or_eof<R>(reader: &mut R, buf: &mut [u8]) -> Result<Option<()>, FramingError>
where
    R: AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]).await {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(FramingError::Truncated),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(FramingError::Io(e)),
        }
    }
    Ok(Some(()))
}

/// Read one framed message. `Ok(None)` is a clean EOF at a frame
/// boundary (the browser closed the port).
pub async fn read_message_text<R>(reader: &mut R) -> Result<Option<String>, FramingError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    match read_exact_or_eof(reader, &mut header).await? {
        Some(()) => {}
        None => return Ok(None),
    }
    let len = u32::from_le_bytes(header);
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len as usize];
    if read_exact_or_eof(reader, &mut payload).await?.is_none() && len > 0 {
        return Err(FramingError::Truncated);
    }
    let text = String::from_utf8(payload).map_err(FramingError::InvalidUtf8)?;
    Ok(Some(text))
}

/// Write one framed message and flush: stdout must never carry
/// partial unframed bytes.
pub async fn write_message_text<W>(writer: &mut W, text: &str) -> Result<(), FramingError>
where
    W: AsyncWrite + Unpin,
{
    let len = u32::try_from(text.len()).map_err(|_| FramingError::FrameTooLarge(u32::MAX))?;
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    writer
        .write_all(&len.to_le_bytes())
        .await
        .map_err(FramingError::Io)?;
    writer
        .write_all(text.as_bytes())
        .await
        .map_err(FramingError::Io)?;
    writer.flush().await.map_err(FramingError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trips_through_duplex_pipe() {
        // Given a duplex pipe standing in for the browser port.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);

        // When one side writes a framed message and the other reads,
        // Then the identical text comes back.
        write_message_text(&mut ext_side, r#"{"type":"focus"}"#)
            .await
            .expect("write frame");
        let read_back = read_message_text(&mut bridge_side)
            .await
            .expect("read frame");
        assert_eq!(read_back.as_deref(), Some(r#"{"type":"focus"}"#));
    }

    #[tokio::test]
    async fn partial_writes_are_assembled_across_reads() {
        // Given a frame dribbled in pieces: split header, split payload.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);
        let text = r#"{"type":"unfocus","tabId":7}"#;
        let mut frame = (text.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(text.as_bytes());

        ext_side.write_all(&frame[..2]).await.expect("chunk 1");
        ext_side.write_all(&frame[2..9]).await.expect("chunk 2");
        ext_side.write_all(&frame[9..]).await.expect("chunk 3");

        // Then one read yields the whole reassembled message.
        let read_back = read_message_text(&mut bridge_side)
            .await
            .expect("read frame");
        assert_eq!(read_back.as_deref(), Some(text));
    }

    #[tokio::test]
    async fn clean_eof_at_frame_boundary_is_none() {
        // Given a pipe whose writer end closes with nothing pending.
        let (ext_side, mut bridge_side) = tokio::io::duplex(64);
        drop(ext_side);

        // Then the read reports EOF, not an error.
        let read_back = read_message_text(&mut bridge_side)
            .await
            .expect("read at EOF");
        assert!(read_back.is_none());
    }

    #[tokio::test]
    async fn eof_after_a_delivered_frame_reads_as_none_next() {
        // Given one complete frame followed by writer close.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);
        write_message_text(&mut ext_side, "{}")
            .await
            .expect("write frame");
        drop(ext_side);

        // Then the frame reads, and the following read is clean EOF.
        assert_eq!(
            read_message_text(&mut bridge_side)
                .await
                .expect("first read"),
            Some("{}".to_owned())
        );
        assert!(
            read_message_text(&mut bridge_side)
                .await
                .expect("second read")
                .is_none()
        );
    }

    #[tokio::test]
    async fn truncated_payload_is_an_error() {
        // Given a header promising 10 bytes but only 3 delivered.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);
        ext_side
            .write_all(&10u32.to_le_bytes())
            .await
            .expect("header");
        ext_side.write_all(b"abc").await.expect("partial payload");
        drop(ext_side);

        // Then the read fails as truncated rather than partial text.
        let failure = read_message_text(&mut bridge_side).await;
        assert!(matches!(failure, Err(FramingError::Truncated)));
    }

    #[tokio::test]
    async fn oversize_length_prefix_is_rejected() {
        // Given a header advertising more than the frame ceiling.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);
        ext_side
            .write_all(&(MAX_FRAME_BYTES + 1).to_le_bytes())
            .await
            .expect("header");

        // Then the read is rejected before any allocation sized by it.
        let failure = read_message_text(&mut bridge_side).await;
        assert!(matches!(failure, Err(FramingError::FrameTooLarge(_))));
    }

    #[tokio::test]
    async fn non_utf8_payload_is_rejected() {
        // Given a framed payload that is not UTF-8.
        let (mut ext_side, mut bridge_side) = tokio::io::duplex(64);
        ext_side
            .write_all(&2u32.to_le_bytes())
            .await
            .expect("header");
        ext_side.write_all(&[0xff, 0xfe]).await.expect("payload");

        // Then the read fails as invalid UTF-8.
        let failure = read_message_text(&mut bridge_side).await;
        assert!(matches!(failure, Err(FramingError::InvalidUtf8(_))));
    }
}
