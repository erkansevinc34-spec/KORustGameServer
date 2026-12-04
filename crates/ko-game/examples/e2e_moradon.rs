mod e2e_client;

use std::env;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use e2e_client::{
    decode_plain_frame, decode_server_frame, encode_aes_game_frame, encode_aes_login_frame,
    encode_plain_frame, read_frame, unpack_compressed, ClientPacket,
};
use ko_protocol::{AesCryption, LoginOpcode, Opcode, Packet, PacketReader};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_DEADLINE: Duration = Duration::from_secs(30);
const GAME_DEADLINE: Duration = Duration::from_secs(120);

#[tokio::main]
async fn main() -> Result<()> {
    let login_addr = env::var("ENKO_LOGIN_ADDR").unwrap_or_else(|_| "ko-server:15100".into());
    let game_addr = env::var("ENKO_GAME_ADDR").unwrap_or_else(|_| "ko-server:15001".into());
    let account = env::var("ENKO_E2E_ACCOUNT").context("ENKO_E2E_ACCOUNT is required")?;
    let password = env::var("ENKO_E2E_PASSWORD").context("ENKO_E2E_PASSWORD is required")?;
    let character = env::var("ENKO_E2E_CHARACTER").context("ENKO_E2E_CHARACTER is required")?;

    timeout(
        LOGIN_DEADLINE,
        verify_login_server(&login_addr, &account, &password),
    )
    .await
    .context("Login Server E2E deadline exceeded")??;
    let result = timeout(
        GAME_DEADLINE,
        verify_game_server(&game_addr, &account, &password, &character),
    )
    .await
    .context("Game Server E2E deadline exceeded")??;

    println!(
        "E2E_OK version={} zone={} npc_count={}",
        result.version, result.zone, result.npc_count
    );
    Ok(())
}

struct GameResult {
    version: u16,
    zone: u16,
    npc_count: u16,
}

async fn verify_login_server(addr: &str, account: &str, password: &str) -> Result<()> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    stream.set_nodelay(true)?;

    send_frame(
        &mut stream,
        encode_plain_frame(LoginOpcode::LsCryption as u8, &[]),
    )
    .await?;
    let key_packet = recv_plain(&mut stream).await?;
    assert_opcode(&key_packet, LoginOpcode::LsCryption as u8, "login AES key")?;
    if key_packet.data.len() != 17 || key_packet.data[0] != 16 {
        bail!("invalid login AES key response");
    }
    let mut key = [0u8; 16];
    key.copy_from_slice(&key_packet.data[1..17]);
    let mut aes = AesCryption::new();
    aes.set_key(key);

    let mut login = Packet::new(LoginOpcode::LsLoginReq as u8);
    login.write_string(account);
    login.write_string(password);
    send_frame(
        &mut stream,
        encode_aes_login_frame(&aes, login.opcode, &login.data),
    )
    .await?;
    let response = recv_server(&mut stream, &aes).await?;
    assert_opcode(&response, LoginOpcode::LsLoginReq as u8, "login response")?;
    if response.data.get(2) != Some(&1) {
        bail!(
            "login server rejected disposable account: {:02X?}",
            response.data
        );
    }

    let mut list = Packet::new(LoginOpcode::LsServerList as u8);
    list.write_u16(0);
    send_frame(
        &mut stream,
        encode_aes_login_frame(&aes, list.opcode, &list.data),
    )
    .await?;
    let list_response = recv_server(&mut stream, &aes).await?;
    assert_opcode(
        &list_response,
        LoginOpcode::LsServerList as u8,
        "server list",
    )?;
    if list_response.data.get(2).copied().unwrap_or(0) == 0 {
        bail!("login server returned an empty server list");
    }

    send_frame(
        &mut stream,
        encode_aes_login_frame(&aes, LoginOpcode::LsServerSelect as u8, &[]),
    )
    .await?;
    let ping = recv_plain(&mut stream).await?;
    assert_opcode(
        &ping,
        LoginOpcode::LsVersionReq as u8,
        "post-select version",
    )?;
    let version = read_u16(&ping.data, 0)?;
    if version != 2603 {
        bail!("login server advertised {version}, expected 2603");
    }
    Ok(())
}

async fn verify_game_server(
    addr: &str,
    account: &str,
    password: &str,
    character: &str,
) -> Result<GameResult> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    stream.set_nodelay(true)?;

    send_frame(
        &mut stream,
        encode_plain_frame(Opcode::WizVersionCheck as u8, &[]),
    )
    .await?;
    let version_packet = recv_plain(&mut stream).await?;
    assert_opcode(
        &version_packet,
        Opcode::WizVersionCheck as u8,
        "game version",
    )?;
    let mut vr = PacketReader::new(&version_packet.data);
    let _pvp = vr.read_u8().context("missing PVP flag")?;
    let version = vr.read_u16().context("missing game version")?;
    let key_len = vr.read_u8().context("missing key length")? as usize;
    if version != 2603 || key_len != 16 {
        bail!("unexpected game version/key response: version={version} key_len={key_len}");
    }
    let mut key = [0u8; 16];
    for byte in &mut key {
        *byte = vr.read_u8().context("short game AES key")?;
    }
    let mut aes = AesCryption::new();
    aes.set_key(key);
    let mut sequence = 0u8;

    let mut login = Packet::new(Opcode::WizLogin as u8);
    login.write_string(account);
    login.write_string(password);
    send_game(&mut stream, &aes, &mut sequence, &login).await?;
    let login_response = recv_server(&mut stream, &aes).await?;
    assert_opcode(&login_response, Opcode::WizLogin as u8, "game login")?;
    let nation = login_response
        .data
        .first()
        .copied()
        .context("missing nation")?;
    if nation == 0xFF {
        bail!("game server rejected account");
    }
    let captcha = recv_server(&mut stream, &aes).await?;
    assert_opcode(&captcha, Opcode::WizCaptcha as u8, "captcha ready")?;

    if nation == 0 {
        let mut nation_packet = Packet::new(Opcode::WizSelNation as u8);
        nation_packet.write_u8(1);
        send_game(&mut stream, &aes, &mut sequence, &nation_packet).await?;
        let selected = recv_server(&mut stream, &aes).await?;
        assert_opcode(&selected, Opcode::WizSelNation as u8, "nation selection")?;
        if selected.data != [1] {
            bail!("nation selection failed: {:02X?}", selected.data);
        }
    }

    let mut allchar = Packet::new(Opcode::WizAllcharInfoReq as u8);
    allchar.write_u8(1);
    send_game(&mut stream, &aes, &mut sequence, &allchar).await?;
    let list = recv_server(&mut stream, &aes).await?;
    assert_opcode(
        &list,
        Opcode::WizAllcharInfoReq as u8,
        "initial character list",
    )?;

    let mut create = Packet::new(Opcode::WizNewChar as u8);
    create.write_u8(0);
    create.write_string(character);
    create.write_u8(1);
    create.write_u16(101);
    create.write_u8(0);
    create.write_u32(0);
    for _ in 0..5 {
        create.write_u8(60);
    }
    send_game(&mut stream, &aes, &mut sequence, &create).await?;
    let created = recv_server(&mut stream, &aes).await?;
    assert_opcode(&created, Opcode::WizNewChar as u8, "character creation")?;
    if created.data != [0] {
        bail!("character creation failed: {:02X?}", created.data);
    }
    let refreshed = recv_server(&mut stream, &aes).await?;
    assert_opcode(
        &refreshed,
        Opcode::WizAllcharInfoReq as u8,
        "refreshed character list",
    )?;

    let mut select = Packet::new(Opcode::WizSelChar as u8);
    select.write_string(account);
    select.write_string(character);
    select.write_u8(0);
    send_game(&mut stream, &aes, &mut sequence, &select).await?;
    let selected = recv_server(&mut stream, &aes).await?;
    assert_opcode(&selected, Opcode::WizSelChar as u8, "character selection")?;
    if selected.data.first() != Some(&1) {
        bail!("character selection failed: {:02X?}", selected.data);
    }
    let zone = read_u16(&selected.data, 1)?;
    if zone != 21 {
        bail!("character selected into zone {zone}, expected Moradon 21");
    }

    let mut phase1 = Packet::new(Opcode::WizGamestart as u8);
    phase1.write_u8(1);
    send_game(&mut stream, &aes, &mut sequence, &phase1).await?;
    let mut npc_ids = Vec::new();
    let mut saw_phase1_end = false;
    for _ in 0..100 {
        let packet = recv_server(&mut stream, &aes).await?;
        if packet.opcode == Opcode::WizNpcRegion as u8 {
            let mut reader = PacketReader::new(&packet.data);
            let count = reader.read_u16().unwrap_or(0);
            for _ in 0..count {
                if let Some(id) = reader.read_u32() {
                    npc_ids.push(id);
                }
            }
        }
        if packet.opcode == Opcode::WizGamestart as u8 && packet.data.is_empty() {
            saw_phase1_end = true;
            break;
        }
    }
    if !saw_phase1_end {
        bail!("GAMESTART phase 1 completion packet not received");
    }
    if npc_ids.is_empty() {
        bail!("Moradon GAMESTART returned no NPC region IDs");
    }

    let mut phase2 = Packet::new(Opcode::WizGamestart as u8);
    phase2.write_u8(2);
    send_game(&mut stream, &aes, &mut sequence, &phase2).await?;

    let requested: Vec<u32> = npc_ids.into_iter().take(20).collect();
    let mut npc_request = Packet::new(Opcode::WizReqNpcIn as u8);
    npc_request.write_u16(requested.len() as u16);
    for id in &requested {
        npc_request.write_u32(*id);
    }
    send_game(&mut stream, &aes, &mut sequence, &npc_request).await?;

    let mut npc_count = 0;
    for _ in 0..100 {
        let packet = recv_server(&mut stream, &aes).await?;
        if packet.opcode == Opcode::WizReqNpcIn as u8 {
            npc_count = read_u16(&packet.data, 0)?;
            if npc_count as usize > requested.len()
                || packet.data.len() < 2 + npc_count as usize * 4
            {
                bail!("malformed Moradon NPC detail response");
            }
            let first_npc_id = u32::from_le_bytes(
                packet.data[2..6]
                    .try_into()
                    .context("missing NPC detail ID")?,
            );
            if !requested.contains(&first_npc_id) {
                bail!("NPC detail response did not contain a requested ID");
            }
            break;
        }
    }
    if npc_count == 0 {
        bail!("Moradon NPC detail response was empty");
    }
    Ok(GameResult {
        version,
        zone,
        npc_count,
    })
}

async fn send_game(
    stream: &mut TcpStream,
    aes: &AesCryption,
    sequence: &mut u8,
    packet: &Packet,
) -> Result<()> {
    *sequence = sequence.wrapping_add(1);
    send_frame(
        stream,
        encode_aes_game_frame(aes, *sequence, packet.opcode, &packet.data),
    )
    .await
}

async fn send_frame(stream: &mut TcpStream, frame: Vec<u8>) -> Result<()> {
    timeout(IO_TIMEOUT, stream.write_all(&frame)).await??;
    Ok(())
}

async fn recv_plain(stream: &mut TcpStream) -> Result<ClientPacket> {
    let frame = timeout(IO_TIMEOUT, read_frame(stream)).await??;
    decode_plain_frame(&frame)
}

async fn recv_server(stream: &mut TcpStream, aes: &AesCryption) -> Result<ClientPacket> {
    let frame = timeout(IO_TIMEOUT, read_frame(stream)).await??;
    unpack_compressed(decode_server_frame(aes, &frame)?)
}

fn assert_opcode(packet: &ClientPacket, expected: u8, step: &str) -> Result<()> {
    if packet.opcode != expected {
        bail!(
            "{step}: expected opcode 0x{expected:02X}, got 0x{:02X}",
            packet.opcode
        );
    }
    Ok(())
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    let bytes: [u8; 2] = data
        .get(offset..offset + 2)
        .context("short u16 field")?
        .try_into()?;
    Ok(u16::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_packet_round_trips() {
        let frame = encode_plain_frame(0x2B, &[0x33, 0x0A]);
        assert_eq!(&frame[..4], &[0xAA, 0x55, 0x03, 0x00]);
        assert_eq!(&frame[frame.len() - 2..], &[0x55, 0xAA]);
        let packet = decode_plain_frame(&frame).expect("valid frame");
        assert_eq!(packet.opcode, 0x2B);
        assert_eq!(packet.data, vec![0x33, 0x0A]);
    }

    #[test]
    fn aes_login_frame_has_no_sequence_byte() {
        let mut aes = AesCryption::new();
        aes.set_key(*b"0123456789ABCDEF");
        let frame = encode_aes_login_frame(&aes, 0xF3, &[1, 2]);
        assert_eq!(frame[4], 0x01);
        let plaintext = aes.decrypt(&frame[5..frame.len() - 2]).expect("decrypt");
        assert_eq!(plaintext, vec![0xF3, 1, 2]);
    }

    #[test]
    fn aes_game_frame_includes_sequence_byte() {
        let mut aes = AesCryption::new();
        aes.set_key(*b"0123456789ABCDEF");
        let frame = encode_aes_game_frame(&aes, 7, 0x01, &[3, 4]);
        let plaintext = aes.decrypt(&frame[5..frame.len() - 2]).expect("decrypt");
        assert_eq!(plaintext, vec![7, 0x01, 3, 4]);
    }

    #[test]
    fn aes_server_frame_decodes_opcode_and_data() {
        let mut aes = AesCryption::new();
        aes.set_key(*b"0123456789ABCDEF");
        let frame = encode_aes_login_frame(&aes, 0xC0, &[1, 2, 1]);
        let packet = e2e_client::decode_aes_server_frame(&aes, &frame).expect("decode");
        assert_eq!(packet.opcode, 0xC0);
        assert_eq!(packet.data, vec![1, 2, 1]);
    }

    #[tokio::test]
    async fn framed_reader_handles_fragmented_stream() {
        use tokio::io::{duplex, AsyncWriteExt};
        let frame = encode_plain_frame(0x05, &[1]);
        let (mut writer, mut reader) = duplex(64);
        let expected = frame.clone();
        tokio::spawn(async move {
            writer.write_all(&frame[..3]).await.unwrap();
            writer.write_all(&frame[3..]).await.unwrap();
        });
        assert_eq!(read_frame(&mut reader).await.unwrap(), expected);
    }

    #[test]
    fn server_decoder_accepts_plaintext_heartbeat_after_aes() {
        let mut aes = AesCryption::new();
        aes.set_key(*b"0123456789ABCDEF");
        let packet = decode_server_frame(&aes, &encode_plain_frame(0x02, &[])).unwrap();
        assert_eq!(packet.opcode, 0x02);
        assert!(packet.data.is_empty());
    }

    #[test]
    fn compressed_packet_unwraps_to_original_opcode() {
        let original = Packet::with_data(0x1C, vec![0x5A; 600]);
        let compressed = original.to_compressed().expect("compressed wrapper");
        let wrapper = ClientPacket {
            opcode: compressed.opcode,
            data: compressed.data,
        };
        let decoded = unpack_compressed(wrapper).expect("unpack");
        assert_eq!(decoded.opcode, 0x1C);
        assert_eq!(decoded.data, vec![0x5A; 600]);
    }

    #[test]
    fn compressed_packet_rejects_oversized_output_and_nonzero_crc() {
        let original = Packet::with_data(0x1C, vec![0x5A; 600]);
        let compressed = original.to_compressed().expect("compressed wrapper");

        let mut oversized = compressed.clone();
        oversized.data[4..8].copy_from_slice(&(1024_u32 * 1024 + 1).to_le_bytes());
        assert!(unpack_compressed(ClientPacket {
            opcode: oversized.opcode,
            data: oversized.data,
        })
        .is_err());

        let mut bad_crc = compressed;
        bad_crc.data[8..12].copy_from_slice(&1_u32.to_le_bytes());
        assert!(unpack_compressed(ClientPacket {
            opcode: bad_crc.opcode,
            data: bad_crc.data,
        })
        .is_err());
    }
}
