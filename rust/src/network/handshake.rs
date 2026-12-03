//! Handshake module: Clean, synchronous 1-roundtrip authentication over TCP Port 7079.
//! Client sends `AUTH_HELLO <sig_hex>\n`, Host verifies pre-shared passkey signature, sets IS_CONNECTED = true, and replies `AUTH_OK\n`.

use anyhow::{anyhow, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::auth::AuthManager;

#[derive(Debug)]
pub struct HandshakeResult {
    pub peer_id: String,
    pub peer_name: String,
    pub stream: TcpStream,
}

/// Server-side synchronous 1-roundtrip handshake on Port 7079.
pub async fn server_perform_handshake(
    mut stream: TcpStream,
    _host_id: String,
    _host_name: String,
) -> Result<HandshakeResult> {
    stream.set_nodelay(true)?;

    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader.read_line(&mut line).await
        .map_err(|e| anyhow!("Failed to read AUTH_HELLO line: {e}"))?;

    let trimmed = line.trim();
    if !trimmed.starts_with("AUTH_HELLO ") {
        stream.write_all(b"AUTH_ERR: Invalid handshake format\n").await?;
        stream.flush().await?;
        return Err(anyhow!("Invalid handshake format from client: '{trimmed}'"));
    }

    let sig_hex = trimmed.trim_start_matches("AUTH_HELLO ").trim();
    let sig_vec = hex::decode(sig_hex)
        .map_err(|e| anyhow!("Invalid hex signature: {e}"))?;
    let sig_arr: [u8; 64] = sig_vec.try_into()
        .map_err(|_| anyhow!("Signature length must be 64 bytes"))?;

    if let Err(e) = AuthManager::verify_auth_hello(&sig_arr) {
        stream.write_all(b"AUTH_ERR: Signature verification failed\n").await?;
        stream.flush().await?;
        return Err(anyhow!("Passkey signature verification rejected: {e}"));
    }

    // Acknowledge authentication success
    stream.write_all(b"AUTH_OK\n").await?;
    stream.flush().await?;

    Ok(HandshakeResult {
        peer_id: "sentinel_tablet".to_string(),
        peer_name: "Sentinel Tablet".to_string(),
        stream,
    })
}

/// Client-side synchronous 1-roundtrip handshake on Port 7079.
pub async fn client_perform_handshake(
    mut stream: TcpStream,
    _client_id: String,
    auth: &AuthManager,
) -> Result<HandshakeResult> {
    stream.set_nodelay(true)?;

    let sig = auth.sign_auth_hello();
    let hello_cmd = format!("AUTH_HELLO {}\n", hex::encode(sig));
    stream.write_all(hello_cmd.as_bytes()).await
        .map_err(|e| anyhow!("Failed to write AUTH_HELLO: {e}"))?;
    stream.flush().await?;

    let mut reader = BufReader::new(&mut stream);
    let mut response = String::new();
    reader.read_line(&mut response).await
        .map_err(|e| anyhow!("Failed to read AUTH_OK response: {e}"))?;

    if response.trim() != "AUTH_OK" {
        return Err(anyhow!("Host rejected handshake: '{}'", response.trim()));
    }

    Ok(HandshakeResult {
        peer_id: "sentinel_host".to_string(),
        peer_name: "Sentinel Host".to_string(),
        stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_end_to_end_zero_click_handshake() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server_task = crate::runtime::spawn_task(async move {
            let (stream, _) = listener.accept().await.unwrap();
            server_perform_handshake(stream, "host_pc_win11".to_string(), "Sentinel-Host".to_string()).await
        });

        let client_stream = TcpStream::connect(addr).await?;
        let client_auth = AuthManager::new();
        let client_res = client_perform_handshake(client_stream, "tablet_android_12".to_string(), &client_auth).await?;

        let server_res = server_task.await??;

        assert_eq!(client_res.peer_id, "sentinel_host");
        assert_eq!(server_res.peer_id, "sentinel_tablet");
        Ok(())
    }
}
