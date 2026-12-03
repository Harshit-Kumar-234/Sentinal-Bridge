//! Wake-on-LAN module: Constructs and broadcasts 102-byte Magic Packets over UDP Port 9 & 7.

use anyhow::{anyhow, Result};
use std::net::{SocketAddr, UdpSocket};

pub const WOL_PACKET_LEN: usize = 102;
pub const WOL_PORT_DISCARD: u16 = 9;
pub const WOL_PORT_ECHO: u16 = 7;

/// Parse a MAC address string (e.g., "00:50:56:C0:00:08", "00-50-56-C0-00-08", or "005056C00008") into 6 bytes.
pub fn parse_mac_address(mac_str: &str) -> Result<[u8; 6]> {
    let clean = mac_str.replace([':', '-', '.'], "");
    if clean.len() != 12 {
        return Err(anyhow!("Invalid MAC address length (expected 12 hex characters): {mac_str}"));
    }

    let mut mac_bytes = [0u8; 6];
    for i in 0..6 {
        mac_bytes[i] = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16)
            .map_err(|e| anyhow!("Invalid hex byte in MAC address: {e}"))?;
    }
    Ok(mac_bytes)
}

/// Construct the standard 102-byte Magic Packet: 6 bytes of 0xFF followed by 16 repetitions of the 6-byte MAC.
pub fn build_magic_packet(mac_bytes: &[u8; 6]) -> [u8; WOL_PACKET_LEN] {
    let mut packet = [0u8; WOL_PACKET_LEN];
    // Sync stream: 6 bytes of 0xFF
    packet[..6].copy_from_slice(&[0xFF; 6]);
    // Target MAC repeated 16 times
    for i in 0..16 {
        let offset = 6 + i * 6;
        packet[offset..offset + 6].copy_from_slice(mac_bytes);
    }
    packet
}

pub fn calculate_subnet_broadcast(ip_str: &str) -> Option<String> {
    let parts: Vec<&str> = ip_str.split('.').collect();
    if parts.len() == 4 {
        Some(format!("{}.{}.{}.255", parts[0], parts[1], parts[2]))
    } else {
        None
    }
}

/// Send a Wake-on-LAN Magic Packet to wake the target PC over UDP Port 9 and Port 7.
/// Broadcasts 3 bursts to both 255.255.255.255 and the /24 subnet broadcast address.
pub fn send_wake_on_lan(mac_address: String, broadcast_ip: String) -> Result<()> {
    let mac_bytes = parse_mac_address(&mac_address)?;
    let packet = build_magic_packet(&mac_bytes);

    let socket = UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| anyhow!("Failed to bind local UDP socket for WoL: {e}"))?;
    socket
        .set_broadcast(true)
        .map_err(|e| anyhow!("Failed to set UDP socket broadcast flag: {e}"))?;

    let mut target_addrs: Vec<SocketAddr> = Vec::new();

    // 1. Global broadcast on Ports 9 and 7
    if let Ok(a9) = format!("255.255.255.255:{WOL_PORT_DISCARD}").parse() {
        target_addrs.push(a9);
    }
    if let Ok(a7) = format!("255.255.255.255:{WOL_PORT_ECHO}").parse() {
        target_addrs.push(a7);
    }

    // 2. Subnet broadcast on Ports 9 and 7
    let clean_ip = broadcast_ip.trim();
    if !clean_ip.is_empty() {
        if let Some(subnet_bcast) = calculate_subnet_broadcast(clean_ip) {
            if let Ok(a9) = format!("{subnet_bcast}:{WOL_PORT_DISCARD}").parse() {
                target_addrs.push(a9);
            }
            if let Ok(a7) = format!("{subnet_bcast}:{WOL_PORT_ECHO}").parse() {
                target_addrs.push(a7);
            }
        }
        if let Ok(direct_addr) = format!("{clean_ip}:{WOL_PORT_DISCARD}").parse() {
            target_addrs.push(direct_addr);
        }
    }

    // Send 3 bursts to ensure delivery across routers and switches
    for _ in 0..3 {
        for addr in &target_addrs {
            let _ = socket.send_to(&packet, addr);
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }

    Ok(())
}

/// Built-in WoL Packet Verifier: Listens on UDP Port 9 and alerts when a Magic Packet is received.
pub fn start_wol_sniffer() {
    std::thread::Builder::new()
        .name("sentinel_wol_sniffer".to_string())
        .spawn(|| {
            let socket = match UdpSocket::bind("0.0.0.0:9") {
                Ok(s) => s,
                Err(_) => match UdpSocket::bind("0.0.0.0:0") {
                    Ok(s) => s,
                    Err(_) => return,
                },
            };

            let mut buf = [0u8; 256];
            while let Ok((len, peer)) = socket.recv_from(&mut buf) {
                if len >= WOL_PACKET_LEN && buf[..6] == [0xFF; 6] {
                    let mac = &buf[6..12];
                    let mut valid = true;
                    for i in 1..16 {
                        let offset = 6 + i * 6;
                        if &buf[offset..offset + 6] != mac {
                            valid = false;
                            break;
                        }
                    }
                    if valid {
                        let mac_str = format!(
                            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                        );
                        println!("[WoL Verified!] Magic Packet received on UDP Port 9 from {} for MAC {}!", peer, mac_str);
                    }
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_magic_packet_structure_and_length() {
        let mac_str = "00:50:56:C0:00:08";
        let mac_bytes = parse_mac_address(mac_str).expect("Valid MAC");
        assert_eq!(mac_bytes, [0x00, 0x50, 0x56, 0xC0, 0x00, 0x08]);

        let packet = build_magic_packet(&mac_bytes);
        assert_eq!(packet.len(), 102);

        // First 6 bytes must be 0xFF
        assert_eq!(&packet[..6], &[0xFF; 6]);

        // Next 16 chunks of 6 bytes must equal mac_bytes
        for i in 0..16 {
            let offset = 6 + i * 6;
            assert_eq!(&packet[offset..offset + 6], &mac_bytes);
        }
    }

    #[test]
    fn test_invalid_mac_fails() {
        assert!(parse_mac_address("00:50:56:INVALID").is_err());
        assert!(parse_mac_address("00:11").is_err());
    }
}
