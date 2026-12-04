use anyhow::{bail, Result};
use ko_protocol::AesCryption;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, PartialEq, Eq)]
pub struct ClientPacket {
    pub opcode: u8,
    pub data: Vec<u8>,
}

pub fn encode_plain_frame(opcode: u8, data: &[u8]) -> Vec<u8> {
    let payload_len = 1 + data.len();
    let mut frame = Vec::with_capacity(payload_len + 6);
    frame.extend_from_slice(&[0xAA, 0x55]);
    frame.extend_from_slice(&(payload_len as u16).to_le_bytes());
    frame.push(opcode);
    frame.extend_from_slice(data);
    frame.extend_from_slice(&[0x55, 0xAA]);
    frame
}

pub fn decode_plain_frame(frame: &[u8]) -> Result<ClientPacket> {
    let payload = framed_payload(frame)?;
    Ok(ClientPacket {
        opcode: payload[0],
        data: payload[1..].to_vec(),
    })
}

pub fn encode_aes_login_frame(aes: &AesCryption, opcode: u8, data: &[u8]) -> Vec<u8> {
    encode_aes_frame(aes, &[&[opcode], data].concat())
}

pub fn encode_aes_game_frame(aes: &AesCryption, sequence: u8, opcode: u8, data: &[u8]) -> Vec<u8> {
    encode_aes_frame(aes, &[&[sequence, opcode], data].concat())
}

pub fn decode_aes_server_frame(aes: &AesCryption, frame: &[u8]) -> Result<ClientPacket> {
    let payload = framed_payload(frame)?;
    if payload[0] != 0x01 {
        bail!("missing AES flag");
    }
    let plaintext = aes
        .decrypt(&payload[1..])
        .ok_or_else(|| anyhow::anyhow!("AES decrypt failed"))?;
    if plaintext.is_empty() {
        bail!("empty AES plaintext");
    }
    Ok(ClientPacket {
        opcode: plaintext[0],
        data: plaintext[1..].to_vec(),
    })
}

fn encode_aes_frame(aes: &AesCryption, plaintext: &[u8]) -> Vec<u8> {
    let ciphertext = aes.encrypt(plaintext);
    let payload_len = 1 + ciphertext.len();
    let mut frame = Vec::with_capacity(payload_len + 6);
    frame.extend_from_slice(&[0xAA, 0x55]);
    frame.extend_from_slice(&(payload_len as u16).to_le_bytes());
    frame.push(0x01);
    frame.extend_from_slice(&ciphertext);
    frame.extend_from_slice(&[0x55, 0xAA]);
    frame
}

pub fn decode_server_frame(aes: &AesCryption, frame: &[u8]) -> Result<ClientPacket> {
    let payload = framed_payload(frame)?;
    if payload[0] == 0x01 {
        decode_aes_server_frame(aes, frame)
    } else {
        decode_plain_frame(frame)
    }
}

pub fn unpack_compressed(packet: ClientPacket) -> Result<ClientPacket> {
    const MAX_UNCOMPRESSED_PAYLOAD: usize = 1024 * 1024;

    if packet.opcode != 0x42 {
        return Ok(packet);
    }
    if packet.data.len() < 12 {
        bail!("compressed packet header too short");
    }
    let compressed_len = u32::from_le_bytes(packet.data[0..4].try_into()?) as usize;
    let uncompressed_len = u32::from_le_bytes(packet.data[4..8].try_into()?) as usize;
    let crc = u32::from_le_bytes(packet.data[8..12].try_into()?);
    if packet.data.len() != 12 + compressed_len
        || uncompressed_len == 0
        || uncompressed_len > MAX_UNCOMPRESSED_PAYLOAD
        || crc != 0
    {
        bail!("invalid compressed packet lengths");
    }
    let plaintext = lzf::decompress(&packet.data[12..], uncompressed_len)
        .map_err(|_| anyhow::anyhow!("LZF decompress failed"))?;
    if plaintext.len() != uncompressed_len || plaintext.is_empty() {
        bail!("invalid uncompressed payload");
    }
    Ok(ClientPacket {
        opcode: plaintext[0],
        data: plaintext[1..].to_vec(),
    })
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix).await?;
    if prefix[..2] != [0xAA, 0x55] {
        bail!("invalid frame header");
    }
    let payload_len = u16::from_le_bytes([prefix[2], prefix[3]]) as usize;
    if payload_len == 0 || payload_len > u16::MAX as usize {
        bail!("invalid payload length");
    }
    let mut rest = vec![0u8; payload_len + 2];
    reader.read_exact(&mut rest).await?;
    let mut frame = prefix.to_vec();
    frame.extend_from_slice(&rest);
    framed_payload(&frame)?;
    Ok(frame)
}

fn framed_payload(frame: &[u8]) -> Result<&[u8]> {
    if frame.len() < 7 || frame[..2] != [0xAA, 0x55] || frame[frame.len() - 2..] != [0x55, 0xAA] {
        bail!("invalid Knight Online frame");
    }
    let payload_len = u16::from_le_bytes([frame[2], frame[3]]) as usize;
    if payload_len + 6 != frame.len() || payload_len == 0 {
        bail!("invalid payload length");
    }
    Ok(&frame[4..frame.len() - 2])
}
