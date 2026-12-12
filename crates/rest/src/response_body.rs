//! Reads of outbound HTTP response bodies that stop at a size limit (#3682).

/// Why [`read_limited`] did not return the whole body.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// The body is larger than the limit. Nothing past the limit was read.
    TooLarge {
        /// The limit, in decoded bytes.
        limit: u64,
    },
    /// The transfer failed.
    Transfer(reqwest::Error),
}

/// Reads a response body of at most `limit` decoded bytes, failing as soon as
/// the limit is passed rather than after the whole body has been buffered. A
/// `Content-Length` above the limit fails before any byte of the body is read.
pub(crate) async fn read_limited(
    mut response: reqwest::Response,
    limit: u64,
) -> Result<Vec<u8>, ReadError> {
    if response
        .content_length()
        .is_some_and(|declared| declared > limit)
    {
        return Err(ReadError::TooLarge { limit });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ReadError::Transfer)? {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > limit {
            return Err(ReadError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The first `limit` decoded bytes of a response body, or fewer when the body
/// is shorter or the transfer fails. Nothing past them is read.
pub(crate) async fn read_prefix(mut response: reqwest::Response, limit: usize) -> Vec<u8> {
    let mut body = Vec::new();
    while body.len() < limit
        && let Ok(Some(chunk)) = response.chunk().await
    {
        let take = chunk.len().min(limit - body.len());
        body.extend_from_slice(&chunk[..take]);
    }
    body
}

#[cfg(test)]
pub(crate) mod test_support {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one connection: answers with `status_line` and a chunked body,
    /// without a `Content-Length`, of up to `total` bytes of JSON whitespace.
    /// Returns the base URL and a handle that yields how many body bytes were
    /// written before the peer closed the connection.
    pub(crate) async fn chunked_body_server(
        status_line: &'static str,
        total: usize,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let head = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                 Transfer-Encoding: chunked\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();

            const CHUNK: usize = 16 * 1024;
            let mut frame = format!("{CHUNK:x}\r\n").into_bytes();
            frame.resize(frame.len() + CHUNK, b' ');
            frame.extend_from_slice(b"\r\n");
            let mut sent = 0;
            while sent < total {
                if socket.write_all(&frame).await.is_err() {
                    return sent;
                }
                sent += CHUNK;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
            sent
        });
        (uri, handle)
    }

    /// `document` followed by JSON whitespace, `length` bytes in all.
    pub(crate) fn padded(document: &serde_json::Value, length: usize) -> Vec<u8> {
        let mut body = serde_json::to_vec(document).unwrap();
        assert!(body.len() <= length, "the document is longer than {length}");
        body.resize(length, b' ');
        body
    }
}
