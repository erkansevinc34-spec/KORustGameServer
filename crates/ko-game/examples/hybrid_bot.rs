//! Hibrit Car — headless player client (v1: presence).
//!
//! Connects to the game server like a real client, creates its character if
//! missing, enters the world and idles, keeping the session alive so other
//! players see it standing in the zone.
//!
//! Configuration: `HYBRID_BOTS="account:password:character:race:class;..."`.

mod e2e_client;

use std::env;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use e2e_client::{
    decode_plain_frame, decode_server_frame, encode_aes_game_frame, encode_plain_frame, read_frame,
    unpack_compressed, ClientPacket,
};
use ko_protocol::{AesCryption, Opcode, Packet, PacketReader};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const GAMESTART_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
struct Spec {
    account: String,
    password: String,
    character: String,
    race: u8,
    class: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    let game_addr = env::var("ENKO_GAME_ADDR").unwrap_or_else(|_| "ko-server:15001".into());
    let raw = env::var("HYBRID_BOTS").context("HYBRID_BOTS is required")?;
    let specs: Vec<Spec> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_spec)
        .collect::<Result<_>>()?;

    println!("hybrid_bot: {} bot(s) -> {}", specs.len(), game_addr);
    let mut handles = Vec::new();
    for spec in specs {
        let addr = game_addr.clone();
        handles.push(tokio::spawn(async move {
            loop {
                if let Err(e) = run_bot(&addr, &spec).await {
                    eprintln!("[hybrid:{}] session ended: {e:#}", spec.character);
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    Ok(())
}

fn parse_spec(raw: &str) -> Result<Spec> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 5 {
        bail!("bad HYBRID_BOTS entry '{raw}' (want account:password:character:race:class)");
    }
    Ok(Spec {
        account: parts[0].to_string(),
        password: parts[1].to_string(),
        character: parts[2].to_string(),
        race: parts[3].parse().context("race")?,
        class: parts[4].parse().context("class")?,
    })
}

async fn run_bot(addr: &str, spec: &Spec) -> Result<()> {
    let mut stream = timeout(IO_TIMEOUT, TcpStream::connect(addr)).await??;
    stream.set_nodelay(true)?;

    // Version check -> AES key
    send_frame(
        &mut stream,
        encode_plain_frame(Opcode::WizVersionCheck as u8, &[]),
    )
    .await?;
    let version_packet = recv_plain(&mut stream).await?;
    assert_opcode(&version_packet, Opcode::WizVersionCheck as u8, "game version")?;
    let mut vr = PacketReader::new(&version_packet.data);
    let _pvp = vr.read_u8().context("missing PVP flag")?;
    let version = vr.read_u16().context("missing game version")?;
    let key_len = vr.read_u8().context("missing key length")? as usize;
    if version != 2603 || key_len != 16 {
        bail!("unexpected version/key response: version={version} key_len={key_len}");
    }
    let mut key = [0u8; 16];
    for byte in &mut key {
        *byte = vr.read_u8().context("short game AES key")?;
    }
    let mut aes = AesCryption::new();
    aes.set_key(key);
    let mut sequence = 0u8;

    // Login
    let mut login = Packet::new(Opcode::WizLogin as u8);
    login.write_string(&spec.account);
    login.write_string(&spec.password);
    send_game(&mut stream, &aes, &mut sequence, &login).await?;
    let login_response = recv_server(&mut stream, &aes).await?;
    assert_opcode(&login_response, Opcode::WizLogin as u8, "game login")?;
    let nation = login_response.data.first().copied().context("missing nation")?;
    if nation == 0xFF {
        bail!("game server rejected account {}", spec.account);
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

    // Character list
    let mut allchar = Packet::new(Opcode::WizAllcharInfoReq as u8);
    allchar.write_u8(1);
    send_game(&mut stream, &aes, &mut sequence, &allchar).await?;
    let list = recv_server(&mut stream, &aes).await?;
    assert_opcode(&list, Opcode::WizAllcharInfoReq as u8, "character list")?;
    let exists = contains_ascii(&list.data, &spec.character);

    if !exists {
        let mut create = Packet::new(Opcode::WizNewChar as u8);
        create.write_u8(0);
        create.write_string(&spec.character);
        create.write_u8(spec.race);
        create.write_u16(spec.class);
        create.write_u8(0);
        create.write_u32(0);
        for _ in 0..5 {
            create.write_u8(60);
        }
        send_game(&mut stream, &aes, &mut sequence, &create).await?;
        let created = recv_server(&mut stream, &aes).await?;
        assert_opcode(&created, Opcode::WizNewChar as u8, "character creation")?;
        if created.data != [0] {
            bail!(
                "character creation for {} failed: {:02X?}",
                spec.character,
                created.data
            );
        }
        let _refreshed = recv_server(&mut stream, &aes).await?;
        println!("[hybrid:{}] character created (race={} class={})", spec.character, spec.race, spec.class);
    }

    // Select character
    let mut select = Packet::new(Opcode::WizSelChar as u8);
    select.write_string(&spec.account);
    select.write_string(&spec.character);
    select.write_u8(0);
    send_game(&mut stream, &aes, &mut sequence, &select).await?;
    let selected = recv_server(&mut stream, &aes).await?;
    assert_opcode(&selected, Opcode::WizSelChar as u8, "character select")?;
    if selected.data.first() != Some(&1) {
        bail!("character select failed: {:02X?}", selected.data);
    }
    let zone = if selected.data.len() >= 3 {
        u16::from_le_bytes([selected.data[1], selected.data[2]])
    } else {
        0
    };

    // GameStart phase 1
    let mut phase1 = Packet::new(Opcode::WizGamestart as u8);
    phase1.write_u8(1);
    send_game(&mut stream, &aes, &mut sequence, &phase1).await?;
    let mut saw_end = false;
    for _ in 0..5000 {
        let packet = timeout(GAMESTART_DEADLINE, recv_server(&mut stream, &aes)).await??;
        if packet.opcode == Opcode::WizGamestart as u8 && packet.data.is_empty() {
            saw_end = true;
            break;
        }
    }
    if !saw_end {
        bail!("GameStart phase 1 did not complete");
    }

    // GameStart phase 2
    let mut phase2 = Packet::new(Opcode::WizGamestart as u8);
    phase2.write_u8(2);
    send_game(&mut stream, &aes, &mut sequence, &phase2).await?;
    println!("[hybrid:{}] entered game (zone={zone})", spec.character);

    // Stay online; drain whatever the server sends.
    let mut seen = 0u64;
    loop {
        let frame = timeout(Duration::from_secs(3600), read_frame(&mut stream))
            .await
            .context("idle timeout")??;
        let packet = unpack_compressed(decode_server_frame(&aes, &frame)?)?;
        seen += 1;
        if seen <= 5 {
            println!(
                "[hybrid:{}] recv #{seen} opcode=0x{:02X} len={}",
                spec.character,
                packet.opcode,
                packet.data.len()
            );
        }
    }
}

fn contains_ascii(haystack: &[u8], needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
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
