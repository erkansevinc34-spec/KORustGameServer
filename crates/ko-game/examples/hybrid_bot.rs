//! Hibrit Car — headless player client.
//!
//! Connects to the game server like a real client, creates its character if
//! missing, enters the world and then acts as a "hybrid character":
//!   * `HYBRID_MODE=follow` — walks after `HYBRID_TARGET` and keeps ~4m distance
//!   * `HYBRID_MODE=attack` — closes in and melees `HYBRID_TARGET`
//!
//! Configuration: `HYBRID_BOTS="account:password:character:race:class;..."`.

mod e2e_client;

use std::collections::HashMap;
use std::env;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use e2e_client::{
    decode_plain_frame, decode_server_frame, encode_aes_game_frame, encode_plain_frame, read_frame,
    unpack_compressed, ClientPacket,
};
use ko_protocol::{AesCryption, Opcode, Packet, PacketReader};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const GAMESTART_DEADLINE: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_millis(200);
const MOVE_SPEED: i16 = 60;
const FOLLOW_DIST: f32 = 4.0;
const ATTACK_DIST: f32 = 2.0;
const ATTACK_INTERVAL: Duration = Duration::from_millis(1100);

#[derive(Clone, Debug)]
struct Spec {
    account: String,
    password: String,
    character: String,
    race: u8,
    class: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Follow,
    Attack,
}

#[derive(Clone, Debug)]
struct Entity {
    name: String,
    nation: u8,
    x: f32,
    z: f32,
}

struct Bot {
    target: String,
    mode: Mode,
    my_sid: u32,
    my_x: f32,
    my_z: f32,
    zone: u16,
    entities: HashMap<u32, Entity>,
    pending_req: Vec<u32>,
    last_move: Instant,
    last_attack: Instant,
    last_req: Instant,
    last_note: Instant,
    op_counts: HashMap<u8, u64>,
    my_name: String,
    hp: i16,
    max_hp: i16,
    dead: bool,
    died_at: Option<Instant>,
    last_respawn: Instant,
    aggro: Option<(u32, Instant)>,
    control_path: Option<String>,
    last_ctrl: Instant,
    attack_interval: Duration,
    attack_delay: i16,
}

impl Bot {
    fn new(
        target: String,
        mode: Mode,
        zone: u16,
        my_sid: u32,
        my_x: f32,
        my_z: f32,
    ) -> Self {
        let now = Instant::now();
        Self {
            target,
            mode,
            my_sid,
            my_x,
            my_z,
            zone,
            entities: HashMap::new(),
            pending_req: Vec::new(),
            last_move: now - Duration::from_secs(5),
            last_attack: now - Duration::from_secs(5),
            last_req: now - Duration::from_secs(5),
            last_note: now - Duration::from_secs(30),
            op_counts: HashMap::new(),
            my_name: String::new(),
            hp: 0,
            max_hp: 0,
            dead: false,
            died_at: None,
            last_respawn: now - Duration::from_secs(5),
            aggro: None,
            control_path: std::env::var("HYBRID_CONTROL").ok(),
            last_ctrl: now - Duration::from_secs(5),
            attack_interval: ATTACK_INTERVAL,
            attack_delay: 5000,
        }
    }

    fn on_packet(&mut self, pkt: &ClientPacket, my_label: &str) {
        *self.op_counts.entry(pkt.opcode).or_insert(0) += 1;
        match pkt.opcode {
            x if x == Opcode::WizMyInfo as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                if let Some(sid) = r.read_u32() {
                    self.my_sid = sid;
                }
                let _name = r.read_sbyte_string().unwrap_or_default();
                if let (Some(x), Some(z)) = (r.read_u16(), r.read_u16()) {
                    self.my_x = x as f32 / 10.0;
                    self.my_z = z as f32 / 10.0;
                }
                println!(
                    "[{my_label}] myinfo sid={} pos=({:.1},{:.1}) zone={}",
                    self.my_sid, self.my_x, self.my_z, self.zone
                );
            }
            x if x == Opcode::WizUserInout as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let typ = r.read_u8().unwrap_or(0);
                let _res = r.read_u8();
                let Some(sid) = r.read_u32() else { return };
                if typ == 2 {
                    self.entities.remove(&sid);
                    return;
                }
                if let Some(mut ent) = read_user_info(&mut r) {
                    if typ == 2 {
                        return;
                    }
                    ent.x = ent.x;
                    self.entities.insert(sid, ent);
                }
            }
            x if x == Opcode::WizMove as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let Some(sid) = r.read_u32() else { return };
                let (Some(x), Some(z)) = (r.read_u16(), r.read_u16()) else {
                    return;
                };
                let _y = r.read_u16();
                let _speed = r.read_i16();
                let _echo = r.read_u8();
                let fx = x as f32 / 10.0;
                let fz = z as f32 / 10.0;
                if sid == self.my_sid {
                    self.my_x = fx;
                    self.my_z = fz;
                } else if let Some(e) = self.entities.get_mut(&sid) {
                    e.x = fx;
                    e.z = fz;
                }
            }
            x if x == Opcode::WizHpChange as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let (Some(max_hp), Some(hp), Some(attacker)) =
                    (r.read_i16(), r.read_i16(), r.read_u32())
                else {
                    return;
                };
                if hp != self.hp {
                    println!(
                        "[{my_label}] hp {}/{} (attacker={})",
                        hp, max_hp, attacker
                    );
                }
                self.max_hp = max_hp;
                self.hp = hp;
                if attacker != 0xFFFF_FFFF && attacker != self.my_sid && attacker != 0 {
                    self.aggro = Some((attacker, Instant::now()));
                }
                if hp <= 0 {
                    if !self.dead {
                        self.dead = true;
                        self.died_at = Some(Instant::now());
                        self.aggro = None;
                        println!("[{my_label}] died (hp=0)");
                    }
                } else if self.dead {
                    self.dead = false;
                }
            }
            x if x == Opcode::WizDead as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                if let Some(dead_id) = r.read_u32() {
                    if dead_id == self.my_sid {
                        if !self.dead {
                            self.dead = true;
                            self.died_at = Some(Instant::now());
                            println!("[{my_label}] died (WIZ_DEAD)");
                        }
                    }
                }
            }
            x if x == Opcode::WizRegionChange as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                if r.read_u8() == Some(1) {
                    let count = r.read_u16().unwrap_or(0);
                    for _ in 0..count {
                        if let Some(id) = r.read_u32() {
                            if id != self.my_sid
                                && !self.entities.contains_key(&id)
                                && self.pending_req.len() < 40
                                && !self.pending_req.contains(&id)
                            {
                                self.pending_req.push(id);
                            }
                        }
                    }
                }
            }
            x if x == Opcode::WizReqUserIn as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let count = r.read_u16().unwrap_or(0);
                for _ in 0..count {
                    let _marker = r.read_u8();
                    let Some(sid) = r.read_u32() else { break };
                    if let Some(ent) = read_user_info(&mut r) {
                        self.entities.insert(sid, ent);
                    }
                }
            }
            _ => {}
        }
    }

    async fn tick(
        &mut self,
        wr: &mut tokio::net::tcp::OwnedWriteHalf,
        aes: &AesCryption,
        sequence: &mut u8,
        my_label: &str,
    ) -> Result<()> {
        let now = Instant::now();

        // Per-bot control file (name target mode) reloaded every 2s.
        if let Some(path) = &self.control_path {
            if now.duration_since(self.last_ctrl) > Duration::from_secs(2) {
                self.last_ctrl = now;
                if let Ok(content) = std::fs::read_to_string(path) {
                    for line in content.lines() {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 3 && parts[0].eq_ignore_ascii_case(&self.my_name) {
                            let new_target = parts[1].to_string();
                            let new_mode = if parts[2] == "attack" {
                                Mode::Attack
                            } else {
                                Mode::Follow
                            };
                            let new_interval = parts
                                .get(3)
                                .and_then(|v| v.parse::<u64>().ok())
                                .map(Duration::from_millis)
                                .unwrap_or(ATTACK_INTERVAL);
                            if new_target != self.target || new_mode != self.mode {
                                println!(
                                    "[{my_label}] control: target={} mode={:?} interval={}ms",
                                    new_target,
                                    new_mode,
                                    new_interval.as_millis()
                                );
                            }
                            self.target = new_target;
                            self.mode = new_mode;
                            self.attack_interval = new_interval;
                            self.attack_delay = new_interval.as_millis().min(60000) as i16;
                        }
                    }
                }
            }
        }

        // Dead → respawn via WIZ_REGENE type 1 (restores HP to full).
        if self.dead {
            if now.duration_since(self.last_respawn) > Duration::from_secs(2) {
                let mut p = Packet::new(Opcode::WizRegene as u8);
                p.write_u8(1);
                send_game(wr, aes, sequence, &p).await?;
                self.last_respawn = now;
                println!("[{my_label}] respawn requested");
            }
            return Ok(());
        }

        // Ask for info about unknown entities.
        if !self.pending_req.is_empty() && now.duration_since(self.last_req) > Duration::from_secs(1)
        {
            let ids: Vec<u32> = self.pending_req.drain(..).take(20).collect();
            let mut p = Packet::new(Opcode::WizReqUserIn as u8);
            p.write_u16(ids.len() as u16);
            for id in &ids {
                p.write_u32(*id);
            }
            send_game(wr, aes, sequence, &p).await?;
            self.last_req = now;
        }

        if now.duration_since(self.last_note) > Duration::from_secs(20) {
            let names: Vec<String> = self
                .entities
                .iter()
                .map(|(sid, e)| format!("{}({}/{:.0},{:.0})", e.name, sid, e.x, e.z))
                .collect();
            let ops: Vec<String> = self
                .op_counts
                .iter()
                .map(|(k, v)| format!("{k:02X}:{v}"))
                .collect();
            println!(
                "[{my_label}] state my=({:.0},{:.0}) entities={} [{}] ops=[{}]",
                self.my_x,
                self.my_z,
                self.entities.len(),
                names.join(", "),
                ops.join(" ")
            );
            self.last_note = now;
        }

        // Retaliation: whoever damaged us becomes the attack target for 20s.
        let (mode, target_pos) = match self.aggro {
            Some((sid, at))
                if at.elapsed() < Duration::from_secs(20) && self.entities.contains_key(&sid) =>
            {
                let e = &self.entities[&sid];
                (Mode::Attack, Some((sid, e.x, e.z)))
            }
            _ => (self.mode, self.find_target()),
        };

        let Some((tsid, tx, tz)) = target_pos else {
            if now.duration_since(self.last_note) > Duration::from_secs(20) {
                println!(
                    "[{my_label}] target '{}' not in view (known entities: {})",
                    self.target,
                    self.entities.len()
                );
                self.last_note = now;
            }
            return Ok(());
        };

        let dx = tx - self.my_x;
        let dz = tz - self.my_z;
        let dist = (dx * dx + dz * dz).sqrt();

        let want_dist = match mode {
            Mode::Follow => FOLLOW_DIST,
            Mode::Attack => ATTACK_DIST,
        };

        if dist > want_dist + 0.4 {
            if now.duration_since(self.last_move) < Duration::from_millis(250) {
                return Ok(());
            }
            if dist < 0.05 {
                return Ok(());
            }
            let step = (dist - want_dist).min(3.0).max(0.3);
            let nx = self.my_x + dx / dist * step;
            let nz = self.my_z + dz / dist * step;
            let mut p = Packet::new(Opcode::WizMove as u8);
            p.write_u16((nx * 10.0) as u16);
            p.write_u16((nz * 10.0) as u16);
            p.write_u16(0);
            p.write_i16(MOVE_SPEED);
            p.write_u8(3); // echo = move
            p.write_u16((self.my_x * 10.0) as u16);
            p.write_u16((self.my_z * 10.0) as u16);
            p.write_u16(0);
            send_game(wr, aes, sequence, &p).await?;
            self.my_x = nx;
            self.my_z = nz;
            self.last_move = now;
            println!(
                "[{my_label}] move -> ({nx:.1},{nz:.1}) target={tsid} dist={dist:.1} mode={:?}",
                mode
            );
            return Ok(());
        }

        if mode == Mode::Attack
            && dist <= ATTACK_DIST + 0.4
            && now.duration_since(self.last_attack) >= self.attack_interval
        {
            let mut p = Packet::new(Opcode::WizAttack as u8);
            p.write_u8(1); // bType = normal melee
            p.write_u8(1); // bResult (server overwrites)
            p.write_u32(tsid);
            p.write_i16(self.attack_delay.max(100)); // delaytime (must be >= weapon delay)
            p.write_i16(1); // distance (client-computed; server checks real pos)
            p.write_u8(0);
            p.write_u8(0);
            send_game(wr, aes, sequence, &p).await?;
            self.last_attack = now;
            println!("[{my_label}] attack -> {tsid} dist={dist:.1}");
        }
        Ok(())
    }

    fn find_target(&self) -> Option<(u32, f32, f32)> {
        let needle = self.target.to_lowercase();
        self.entities
            .iter()
            .find(|(_, e)| e.name.to_lowercase() == needle)
            .map(|(sid, e)| (*sid, e.x, e.z))
    }
}

fn read_user_info(r: &mut PacketReader) -> Option<Entity> {
    let name = r.read_sbyte_string()?;
    let nation = r.read_u8()?;
    r.read_u8()?;
    r.read_u8()?;
    r.read_u8()?; // padding
    let _clan_id = r.read_i16()?;
    let _fame = r.read_u8()?;
    let _alliance = r.read_u16()?;
    let _clan_name = r.read_sbyte_string()?;
    let _grade = r.read_u8()?;
    let _ranking = r.read_u8()?;
    let _mark_version = r.read_u16()?;
    let _cape = r.read_u16()?;
    let _cape_rgb = r.read_u32()?;
    let _symbol = r.read_u8()?;
    let _level = r.read_u8()?;
    let _race = r.read_u8()?;
    let _class = r.read_u16()?;
    let x = r.read_u16()? as f32 / 10.0;
    let z = r.read_u16()? as f32 / 10.0;
    let _y = r.read_u16()?;
    Some(Entity {
        name,
        nation,
        x,
        z,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let game_addr = env::var("ENKO_GAME_ADDR").unwrap_or_else(|_| "ko-server:15001".into());
    let raw = env::var("HYBRID_BOTS").context("HYBRID_BOTS is required")?;
    let target = env::var("HYBRID_TARGET").unwrap_or_else(|_| "Bir".into());
    let mode = match env::var("HYBRID_MODE").ok().as_deref() {
        Some("attack") => Mode::Attack,
        _ => Mode::Follow,
    };
    let specs: Vec<Spec> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_spec)
        .collect::<Result<_>>()?;

    println!(
        "hybrid_bot: {} bot(s) -> {} mode={:?} target={}",
        specs.len(),
        game_addr,
        mode,
        target
    );
    let mut handles = Vec::new();
    for spec in specs {
        let addr = game_addr.clone();
        let target = target.clone();
        handles.push(tokio::spawn(async move {
            loop {
                if let Err(e) = run_bot(&addr, &spec, &target, mode).await {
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

async fn run_bot(addr: &str, spec: &Spec, target: &str, mode: Mode) -> Result<()> {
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
        println!(
            "[hybrid:{}] character created (race={} class={})",
            spec.character, spec.race, spec.class
        );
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
    let my_label = format!("hybrid:{}", spec.character);
    let mut bot = Bot::new(target.to_string(), mode, zone, 0, 0.0, 0.0);
    bot.my_name = spec.character.clone();
    let mut saw_end = false;
    for _ in 0..5000 {
        let packet = timeout(GAMESTART_DEADLINE, recv_server(&mut stream, &aes)).await??;
        bot.on_packet(&packet, &my_label);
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

    // Reader task -> channel (so the tick timer never cancels a partial frame).
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(512);
    tokio::spawn(async move {
        loop {
            match read_frame(&mut rd).await {
                Ok(frame) => {
                    if tx.send(frame).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    println!(
        "[{my_label}] boot sid={} pos=({:.1},{:.1}) entities={}",
        bot.my_sid,
        bot.my_x,
        bot.my_z,
        bot.entities.len()
    );
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = tick.tick() => {
                bot.tick(&mut wr, &aes, &mut sequence, &my_label).await?;
            }
            frame = rx.recv() => {
                let Some(frame) = frame else { bail!("server closed connection") };
                if let Ok(pkt) = unpack_compressed(decode_server_frame(&aes, &frame)?) {
                    bot.on_packet(&pkt, &my_label);
                }
            }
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

async fn send_game<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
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

async fn send_frame<W: tokio::io::AsyncWrite + Unpin>(stream: &mut W, frame: Vec<u8>) -> Result<()> {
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
