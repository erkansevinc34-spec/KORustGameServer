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
use ko_protocol::smd::SmdFile;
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
    class: u16,
    x: f32,
    z: f32,
}

#[derive(Clone, Debug)]
struct BuffSlot {
    id: u32,
    name: &'static str,
    party: bool,
    msp: u16,
    next_use: Instant,
    target_idx: usize,
}

fn buff(id: u32, name: &'static str, party: bool, msp: u16) -> BuffSlot {
    BuffSlot {
        id,
        name,
        party,
        msp,
        next_use: Instant::now(),
        target_idx: 0,
    }
}

/// Class buff kit. `party=true` buffs are cast on self and every party member.
fn class_buffs(class: u16) -> Vec<BuffSlot> {
    match class % 100 {
        12 => vec![
            buff(112004, "Strength", true, 10),
            buff(112654, "Undying", true, 240),
            buff(112651, "Insensibility Protector", true, 100),
            buff(112636, "Calm Mind", true, 45),
        ],
        6 => vec![buff(106710, "Rise", true, 50), buff(106705, "Gain", false, 10)],
        8 => vec![buff(108010, "Swift", true, 15)],
        10 => vec![
            buff(110548, "Immunity Fire", true, 80),
            buff(110648, "Immunity Cold", true, 80),
            buff(110748, "Immunity Lightning", true, 80),
        ],
        15 => vec![buff(115710, "Devil Transformation", false, 100)],
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug, Default)]
struct PartyMember {
    name: String,
    hp: i16,
    max_hp: i16,
    mp: i16,
    max_mp: i16,
    class: u16,
    nation: u8,
}

#[derive(Clone, Debug)]
struct SkillSlot {
    id: u32,
    name: &'static str,
    recast: Duration,
    range: f32,
    mp: u16,
    next_use: Instant,
}

fn skill(id: u32, name: &'static str, recast: u32, range: f32, mp: u16) -> SkillSlot {
    SkillSlot {
        id,
        name,
        recast: Duration::from_millis(recast as u64 * 90),
        range,
        mp,
        next_use: Instant::now(),
    }
}

/// Per-class rotation, see docs/HYBRID_CAR_PLAYBOOK.md (USKO 83 classic builds).
/// Returns (attack skills, self-heal skills, attack standoff distance in metres).
fn class_kit(class: u16) -> (Vec<SkillSlot>, Vec<SkillSlot>, f32) {
    match class % 100 {
        6 => (
            vec![
                skill(106580, "Hell Blade", 8, 0.0, 400),
                skill(106570, "Howling Sword", 8, 0.0, 400),
                skill(106575, "Blooding", 210, 0.0, 350),
                skill(106560, "Sword Dancing", 5, 0.0, 300),
                skill(106555, "Thrust", 5, 0.0, 200),
                skill(106557, "Sword Aura", 5, 0.0, 250),
            ],
            vec![],
            2.0,
        ),
        8 => (
            vec![
                skill(108655, "Spike", 112, 0.0, 100),
                skill(108670, "Bloody Beast", 52, 0.0, 100),
                skill(108635, "Thrust", 102, 0.0, 50),
                skill(108615, "Pierce", 102, 0.0, 20),
                skill(108620, "Shock", 52, 0.0, 20),
            ],
            vec![],
            2.0,
        ),
        10 => (
            vec![
                skill(110575, "Igzination", 150, 25.0, 390),
                skill(110570, "Incineration", 213, 20.0, 390),
                skill(110557, "Fire Impact", 203, 25.0, 220),
                skill(110551, "Pillar of Fire", 53, 25.0, 160),
                skill(110535, "Fire Blast", 43, 35.0, 150),
            ],
            vec![],
            10.0,
        ),
        12 => (
            vec![
                skill(112703, "Malice", 74, 25.0, 40),
                skill(112745, "Parasite", 74, 25.0, 100),
                skill(112760, "Massive", 104, 25.0, 180),
                skill(112551, "Hellish", 30, 0.0, 120),
                skill(112542, "Ruin", 20, 0.0, 100),
            ],
            vec![
                skill(112545, "Superior Healing", 35, 25.0, 320),
                skill(112554, "Complete Healing", 54, 25.0, 960),
            ],
            2.0,
        ),
        15 => (
            vec![
                skill(115572, "Critical Bleeding", 20, 0.0, 500),
                skill(115560, "Slice Cutting", 10, 0.0, 350),
                skill(115548, "Quickbleeding", 20, 0.0, 300),
                skill(115563, "Hammer Ledge", 20, 0.0, 450),
                skill(115503, "Smash", 50, 0.0, 30),
            ],
            vec![skill(115700, "Minor Healing", 20, 25.0, 100)],
            2.0,
        ),
        _ => (vec![], vec![], 2.0),
    }
}

static ROSTER_NAMES: std::sync::OnceLock<std::collections::HashSet<String>> =
    std::sync::OnceLock::new();

/// Only bots listed in the roster are hunted in auto mode — real players are ignored.
fn is_roster_bot(name: &str) -> bool {
    match ROSTER_NAMES.get() {
        Some(set) => set.contains(&name.to_lowercase()),
        None => false,
    }
}


/// Ardream walkability grid from the SMD event tiles: 0 = floor, 31/32 = bases, 1 = wall/mountain.
struct MapGrid {
    size: i32,
    unit: f32,
    tiles: Vec<i16>,
}

impl MapGrid {
    fn load(path: &str) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let mut cur = std::io::Cursor::new(data);
        let smd = SmdFile::parse(&mut cur).ok()?;
        Some(Self {
            size: smd.map_size,
            unit: smd.unit_dist,
            tiles: smd.event_grid,
        })
    }

    fn passable_tile(&self, gx: i32, gz: i32) -> bool {
        if gx < 0 || gz < 0 || gx >= self.size || gz >= self.size {
            return false;
        }
        let v = self.tiles[(gx * self.size + gz) as usize];
        // Verified against Ardream monster spawn points: 1 = open ground, 31/32 = bases,
        // 0 = mountain/ridge wall (blocked).
        v != 0
    }

    fn passable(&self, x: f32, z: f32) -> bool {
        self.passable_tile((x / self.unit) as i32, (z / self.unit) as i32)
    }

    /// A* over 8 neighbours. Returns world-space waypoints (start excluded).
    fn astar(&self, sx: f32, sz: f32, tx: f32, tz: f32) -> Vec<(f32, f32)> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let n = self.size;
        let clamp = |v: i32| v.clamp(0, n - 1);
        let start = (clamp((sx / self.unit) as i32), clamp((sz / self.unit) as i32));
        let mut goal = (clamp((tx / self.unit) as i32), clamp((tz / self.unit) as i32));
        if !self.passable_tile(goal.0, goal.1) {
            let mut found = None;
            'outer: for r in 1..40i32 {
                for dz in -r..=r {
                    for dx in -r..=r {
                        if dx.abs() != r && dz.abs() != r {
                            continue;
                        }
                        let (nx, nz) = (goal.0 + dx, goal.1 + dz);
                        if self.passable_tile(nx, nz) {
                            found = Some((nx, nz));
                            break 'outer;
                        }
                    }
                }
            }
            match found {
                Some(t) => goal = t,
                None => return Vec::new(),
            }
        }
        if start == goal {
            return vec![(tx, tz)];
        }
        let h = |x: i32, z: i32| ((x - goal.0).abs() + (z - goal.1).abs()) as f32;
        let mut open: BinaryHeap<Reverse<(u32, i32, i32)>> = BinaryHeap::new();
        let mut gscore: HashMap<(i32, i32), f32> = HashMap::new();
        let mut came: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
        gscore.insert(start, 0.0);
        open.push(Reverse((h(start.0, start.1) as u32, start.0, start.1)));
        let mut found = false;
        let mut expanded = 0usize;
        while let Some(Reverse((_, cx, cz))) = open.pop() {
            if (cx, cz) == goal {
                found = true;
                break;
            }
            expanded += 1;
            if expanded > 50_000 {
                break;
            }
            let cg = *gscore.get(&(cx, cz)).unwrap_or(&1e9);
            for (dx, dz) in [
                (1, 0),
                (-1, 0),
                (0, 1),
                (0, -1),
                (1, 1),
                (1, -1),
                (-1, 1),
                (-1, -1),
            ] {
                let (nx, nz) = (cx + dx, cz + dz);
                if !self.passable_tile(nx, nz) {
                    continue;
                }
                if dx != 0
                    && dz != 0
                    && (!self.passable_tile(cx + dx, cz) || !self.passable_tile(cx, cz + dz))
                {
                    continue;
                }
                let step = if dx != 0 && dz != 0 { 1.4142 } else { 1.0 };
                let ng = cg + step;
                if ng < *gscore.get(&(nx, nz)).unwrap_or(&1e9) {
                    gscore.insert((nx, nz), ng);
                    came.insert((nx, nz), (cx, cz));
                    open.push(Reverse(((ng + h(nx, nz)) as u32, nx, nz)));
                }
            }
        }
        if !found {
            return Vec::new();
        }
        let mut path = Vec::new();
        let mut cur = goal;
        while cur != start {
            path.push((
                cur.0 as f32 * self.unit + self.unit * 0.5,
                cur.1 as f32 * self.unit + self.unit * 0.5,
            ));
            match came.get(&cur) {
                Some(&prev) => cur = prev,
                None => break,
            }
        }
        path.reverse();
        path
    }
}

fn ardream_grid() -> Option<&'static MapGrid> {
    static G: std::sync::OnceLock<Option<MapGrid>> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        let path = std::env::var("HYBRID_ARDREAM_SMD")
            .unwrap_or_else(|_| "/etc/dokploy/freezone_a.smd".to_string());
        let g = MapGrid::load(&path);
        if g.is_none() {
            eprintln!("[hybrid] Ardream walkability grid load failed: {path}");
        }
        g
    })
    .as_ref()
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
    skills: Vec<SkillSlot>,
    heals: Vec<SkillSlot>,
    standoff: f32,
    last_cast: Instant,
    mp: i16,
    mp_known: bool,
    // party / auto battle
    party: HashMap<u32, PartyMember>,
    outbox: Vec<Packet>,
    auto_mode: bool,
    mates: Vec<String>,
    leader_name: String,
    invited: Vec<(String, Instant)>,
    last_invite: Instant,
    my_nation: u8,
    buffs: Vec<BuffSlot>,
    max_mp: i16,
    last_potion: Instant,
    priest_role: u8,
    hold: Option<(u32, Instant)>,
    debuffs: Vec<SkillSlot>,
    res_skill: Option<SkillSlot>,
    heal_threshold: i32,
    path: Vec<(f32, f32)>,
    path_goal: (f32, f32),
    path_at: Instant,
}

/// Verbose per-step movement logging (off by default: huge journal volume).
fn log_moves() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("HYBRID_LOG_MOVE").is_ok())
}

/// Focus-fire priority: enemy priest > mage > rogue > warrior > rest.
fn class_prio(class: u16) -> f32 {
    match class % 100 {
        12 => 0.0,
        10 => 1.0,
        8 => 2.0,
        6 => 3.0,
        _ => 4.0,
    }
}

impl Bot {
    fn new(
        target: String,
        mode: Mode,
        zone: u16,
        my_sid: u32,
        my_x: f32,
        my_z: f32,
        class: u16,
        auto_mode: bool,
        mates: Vec<String>,
        leader_name: String,
        my_nation: u8,
        priest_role: u8,
    ) -> Self {
        let now = Instant::now();
        let (mut skills, mut heals, standoff) = class_kit(class);
        let mut buffs = class_buffs(class);
        let mut debuffs = if matches!(priest_role, 2 | 3) {
            vec![
                skill(112703, "Malice", 74, 25.0, 40),
                skill(112757, "Torment", 94, 25.0, 150),
                skill(112745, "Parasite", 74, 25.0, 100),
                skill(112771, "Superior Parasite", 600, 25.0, 350),
            ]
        } else {
            Vec::new()
        };
        let mut res_skill = if class % 100 == 12 {
            Some(SkillSlot {
                id: 112754,
                name: "Resurrection Of Favors",
                recast: Duration::from_millis(250 * 90),
                range: 5.0,
                mp: 800,
                next_use: now - Duration::from_secs(5),
            })
        } else {
            None
        };
        let heal_threshold = if priest_role == 1 { 40 } else { 70 };
        // El Morad characters use the 2xxxxx skill ids (Karus 112545 -> 212545).
        if class >= 200 {
            for slot in skills.iter_mut() {
                slot.id += 100_000;
            }
            for slot in heals.iter_mut() {
                slot.id += 100_000;
            }
            for slot in debuffs.iter_mut() {
                slot.id += 100_000;
            }
            for slot in buffs.iter_mut() {
                slot.id += 100_000;
            }
            if let Some(r) = res_skill.as_mut() {
                r.id += 100_000;
            }
        }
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
            skills,
            heals,
            standoff,
            last_cast: now - Duration::from_secs(5),
            mp: 0,
            mp_known: false,
            party: HashMap::new(),
            outbox: Vec::new(),
            auto_mode,
            mates,
            leader_name,
            invited: Vec::new(),
            last_invite: Instant::now(),
            my_nation,
            buffs,
            max_mp: 0,
            last_potion: now - Duration::from_secs(5),
            priest_role,
            hold: None,
            debuffs,
            res_skill,
            heal_threshold,
            path: Vec::new(),
            path_goal: (0.0, 0.0),
            path_at: now - Duration::from_secs(10),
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
            x if x == Opcode::WizMspChange as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let (Some(max_mp), Some(mp)) = (r.read_i16(), r.read_i16()) else {
                    return;
                };
                self.max_mp = max_mp;
                self.mp = mp;
                self.mp_known = true;
            }
            x if x == Opcode::WizMagicProcess as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                let sub = r.read_u8().unwrap_or(0);
                if sub == 4 {
                    // MAGIC_FAIL: back off 6s on the failed skill
                    if let (Some(skill_id), Some(caster)) = (r.read_u32(), r.read_u32()) {
                        if (caster & 0xFFFF) == (self.my_sid & 0xFFFF) {
                            let until = Instant::now() + Duration::from_millis(1500);
                            for s in self.skills.iter_mut().chain(self.heals.iter_mut()) {
                                if s.id == skill_id {
                                    s.next_use = until;
                                    println!(
                                        "[{my_label}] skill FAILED: {}({}) -> backoff 1.5s",
                                        s.name, s.id
                                    );
                                }
                            }
                        }
                    }
                }
            }
            x if x == Opcode::WizParty as u8 => {
                let mut r = PacketReader::new(&pkt.data);
                match r.read_u8().unwrap_or(0) {
                    0x02 => {
                        // PARTY_PERMIT (invitation): [u32 leader_sid][string leader_name]
                        if let (Some(leader_sid), Some(leader_name)) =
                            (r.read_u32(), r.read_string())
                        {
                            println!(
                                "[{my_label}] party invite from {leader_name}({leader_sid})"
                            );
                            if self.auto_mode {
                                let mut p = Packet::new(Opcode::WizParty as u8);
                                p.write_u8(0x02);
                                p.write_u8(1); // accept
                                self.outbox.push(p);
                            }
                        }
                    }
                    0x03 => {
                        // PARTY_INSERT: [i16 result] + member info
                        let result = r.read_i16().unwrap_or(0);
                        if result != 1 {
                            println!("[{my_label}] party error {result}");
                            return;
                        }
                        let fields = (
                            r.read_u32(),
                            r.read_u8(),
                            r.read_string(),
                            r.read_i16(),
                            r.read_i16(),
                            r.read_u8(),
                            r.read_u16(),
                            r.read_i16(),
                            r.read_i16(),
                            r.read_u8(),
                        );
                        if let (
                            Some(sid),
                            Some(_idx),
                            Some(name),
                            Some(max_hp),
                            Some(hp),
                            Some(_level),
                            Some(class),
                            Some(max_mp),
                            Some(mp),
                            Some(nation),
                        ) = fields
                        {
                            println!(
                                "[{my_label}] party member {name} sid={sid} hp={hp}/{max_hp} mp={mp}/{max_mp} class={class} nation={nation}"
                            );
                            self.party.insert(
                                sid,
                                PartyMember {
                                    name,
                                    hp,
                                    max_hp,
                                    mp,
                                    max_mp,
                                    class,
                                    nation,
                                },
                            );
                        }
                    }
                    0x04 => {
                        // PARTY_REMOVE: [u32 sid]
                        if let Some(sid) = r.read_u32() {
                            if let Some(m) = self.party.remove(&sid) {
                                println!("[{my_label}] party member left: {}", m.name);
                            }
                            if sid == self.my_sid {
                                self.party.clear();
                            }
                        }
                    }
                    0x05 => {
                        println!("[{my_label}] party disbanded");
                        self.party.clear();
                        self.invited.clear();
                    }
                    0x06 => {
                        // PARTY_HPCHANGE: [u32 sid][i16 max_hp][i16 hp][i16 max_mp][i16 mp]
                        if let (Some(sid), Some(max_hp), Some(hp), Some(max_mp), Some(mp)) = (
                            r.read_u32(),
                            r.read_i16(),
                            r.read_i16(),
                            r.read_i16(),
                            r.read_i16(),
                        ) {
                            if let Some(m) = self.party.get_mut(&sid) {
                                m.max_hp = max_hp;
                                m.hp = hp;
                                m.max_mp = max_mp;
                                m.mp = mp;
                            }
                        }
                    }
                    other => {
                        println!("[{my_label}] party sub 0x{other:02X}");
                    }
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
                        self.hold = None;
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
                            self.aggro = None;
                            println!("[{my_label}] died (WIZ_DEAD)");
                        }
                    } else if let Some((tgt, _)) = self.aggro {
                        if tgt == dead_id {
                            self.aggro = None;
                            println!("[{my_label}] target {dead_id} died -> aggro cleared");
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

        // Flush queued packets (party accepts etc.)
        if !self.outbox.is_empty() {
            let pkts: Vec<Packet> = self.outbox.drain(..).collect();
            for p in pkts {
                send_game(wr, aes, sequence, &p).await?;
            }
        }

        // Party leader invites mates (staggered, retried every 15s).
        if self.auto_mode
            && !self.mates.is_empty()
            && self.my_name.eq_ignore_ascii_case(&self.leader_name)
            && now.duration_since(self.last_invite) >= Duration::from_millis(1500)
        {
            self.invited
                .retain(|(_, at)| at.elapsed() < Duration::from_secs(15));
            let next = self
                .mates
                .iter()
                .find(|m| {
                    !self
                        .party
                        .values()
                        .any(|p| p.name.eq_ignore_ascii_case(m))
                        && !self
                            .invited
                            .iter()
                            .any(|(n, _)| n.eq_ignore_ascii_case(m))
                })
                .cloned();
            if let Some(m) = next {
                self.last_invite = now;
                self.invited.push((m.clone(), now));
                let mut p = Packet::new(Opcode::WizParty as u8);
                // 0x01 creates the party (leader not in a party yet), 0x03 invites into it
                p.write_u8(if self.party.is_empty() { 0x01 } else { 0x03 });
                p.write_string(&m);
                p.write_u8(0);
                send_game(wr, aes, sequence, &p).await?;
                println!("[{my_label}] party invite -> {m}");
            }
        }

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

        // Dead → wait up to 7 s for a priest resurrection, then self-respawn (WIZ_REGENE type 1).
        if self.dead {
            let waited = self
                .died_at
                .map(|t| now.duration_since(t).as_secs())
                .unwrap_or(99);
            if waited > 7 && now.duration_since(self.last_respawn) > Duration::from_secs(2) {
                let mut p = Packet::new(Opcode::WizRegene as u8);
                p.write_u8(1);
                send_game(wr, aes, sequence, &p).await?;
                self.last_respawn = now;
                println!("[{my_label}] respawn requested");
            }
            return Ok(());
        }

        // ── Resurrect dead party member (priest) ────────────────────
        {
            let res_ready = self
                .res_skill
                .as_ref()
                .map(|r| now >= r.next_use)
                .unwrap_or(false);
            if self.auto_mode && res_ready && now.duration_since(self.last_cast) >= Duration::from_millis(700)
            {
                let dead_mate = self
                    .party
                    .iter()
                    .find(|(sid, m)| m.hp <= 0 && self.entities.contains_key(sid))
                    .map(|(sid, m)| (*sid, m.name.clone()));
                if let Some((sid, name)) = dead_mate {
                    if let Some(res) = self.res_skill.as_mut() {
                        let (id, rname, recast) = (res.id, res.name, res.recast);
                        send_magic(wr, aes, sequence, 1, id, self.my_sid, sid).await?;
                        send_magic(wr, aes, sequence, 3, id, self.my_sid, sid).await?;
                        res.next_use = now + recast;
                        self.last_cast = now;
                        println!("[{my_label}] resurrect {rname}({id}) -> {name}({sid})");
                        return Ok(());
                    }
                }
            }
        }

        // ── Buffs (self + party, refreshed when they run out) ───────
        {
            let idle_ok = now.duration_since(self.last_move) >= Duration::from_millis(700);
            let cast_gap_ok = now.duration_since(self.last_cast) >= Duration::from_millis(650);
            if self.auto_mode && idle_ok && cast_gap_ok && self.priest_role != 2 {
                if let Some(i) = self.buffs.iter().position(|b| {
                    now >= b.next_use && (!self.mp_known || self.mp as i32 >= b.msp as i32)
                }) {
                    let (id, name, party) = {
                        let b = &self.buffs[i];
                        (b.id, b.name, b.party)
                    };
                    let mut targets: Vec<u32> = vec![self.my_sid];
                    if party {
                        for m in self.party.keys() {
                            if *m != self.my_sid {
                                targets.push(*m);
                            }
                        }
                    }
                    let idx = self.buffs[i].target_idx % targets.len();
                    let tsid = targets[idx];
                    send_magic(wr, aes, sequence, 1, id, self.my_sid, tsid).await?;
                    send_magic(wr, aes, sequence, 3, id, self.my_sid, tsid).await?;
                    self.buffs[i].target_idx = idx + 1;
                    if self.buffs[i].target_idx >= targets.len() {
                        self.buffs[i].target_idx = 0;
                        self.buffs[i].next_use = now + Duration::from_secs(240);
                    } else {
                        self.buffs[i].next_use = now + Duration::from_millis(900);
                    }
                    self.last_cast = now;
                    println!("[{my_label}] buff {name}({id}) -> {tsid}");
                    return Ok(());
                }
            }
        }

        // ── Potions: real potion skills, bot-only unlimited stock ───
        {
            let idle_ok = now.duration_since(self.last_move) >= Duration::from_millis(700);
            let cast_gap_ok = now.duration_since(self.last_cast) >= Duration::from_millis(650);
            if self.auto_mode
                && idle_ok
                && cast_gap_ok
                && self.max_hp > 0
                && self.hp > 0
                && now.duration_since(self.last_potion) >= Duration::from_millis(2500)
            {
                let hp_pct = self.hp as i32 * 100 / self.max_hp as i32;
                let mp_pct = if self.max_mp > 0 {
                    self.mp as i32 * 100 / self.max_mp as i32
                } else {
                    100
                };
                let pot = if hp_pct < 55 {
                    Some((500005u32, "HP"))
                } else if self.mp_known && self.max_mp > 0 && mp_pct < 30 {
                    Some((500010u32, "MP"))
                } else {
                    None
                };
                if let Some((id, label)) = pot {
                    send_magic(wr, aes, sequence, 1, id, self.my_sid, self.my_sid).await?;
                    send_magic(wr, aes, sequence, 3, id, self.my_sid, self.my_sid).await?;
                    self.last_potion = now;
                    self.last_cast = now;
                    println!(
                        "[{my_label}] potion {label} hp={}/{} mp={}/{}",
                        self.hp, self.max_hp, self.mp, self.max_mp
                    );
                    return Ok(());
                }
            }
        }

        if self.try_party_heal(wr, aes, sequence, my_label, now).await? {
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
            _ => {
                if self.auto_mode {
                    match self.pick_enemy(now) {
                        Some(t) => (Mode::Attack, Some(t)),
                        None => (Mode::Follow, self.advance_goal()),
                    }
                } else {
                    (self.mode, self.find_target())
                }
            }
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
            Mode::Attack => self.standoff.max(ATTACK_DIST),
        };

        if dist > want_dist + 0.4 {
            if now.duration_since(self.last_move) < Duration::from_millis(250) {
                return Ok(());
            }
            if dist < 0.05 {
                return Ok(());
            }
            let (nx, nz);
            if self.line_clear(self.my_x, self.my_z, tx, tz) && (mode == Mode::Attack || dist < 8.0)
            {
                let step = (dist - want_dist).min(3.0).max(0.3);
                nx = self.my_x + dx / dist * step;
                nz = self.my_z + dz / dist * step;
                self.path.clear();
            } else {
                // Obstacles in the way: follow an A* path over the tile grid.
                let goal_changed = (self.path_goal.0 - tx).abs() > 1.5
                    || (self.path_goal.1 - tz).abs() > 1.5;
                if self.path.is_empty()
                    || goal_changed
                    || now.duration_since(self.path_at) > Duration::from_secs(3)
                {
                    self.path = match (self.zone, ardream_grid()) {
                        (72, Some(g)) => g.astar(self.my_x, self.my_z, tx, tz),
                        _ => Vec::new(),
                    };
                    self.path_goal = (tx, tz);
                    self.path_at = now;
                }
                while let Some(&(px, pz)) = self.path.first() {
                    if ((px - self.my_x).powi(2) + (pz - self.my_z).powi(2)).sqrt() < 1.4 {
                        self.path.remove(0);
                    } else {
                        break;
                    }
                }
                match self.path.first().copied() {
                    Some((px, pz)) => {
                        let ddx = px - self.my_x;
                        let ddz = pz - self.my_z;
                        let dd = (ddx * ddx + ddz * ddz).sqrt().max(0.01);
                        let step = dd.min(2.4).max(0.3);
                        nx = self.my_x + ddx / dd * step;
                        nz = self.my_z + ddz / dd * step;
                    }
                    None => {
                        // No route (or waiting at the advance goal): stay put instead of
                        // walking through walls.
                        return Ok(());
                    }
                }
                if !self.passable_here(nx, nz) {
                    return Ok(());
                }
            }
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
            if log_moves() {
                println!(
                    "[{my_label}] move -> ({nx:.1},{nz:.1}) target={tsid} dist={dist:.1} mode={:?}",
                    mode
                );
            }
            return Ok(());
        }

        // ── Casting gate: never start a cast while moving (server sets cast_failed) ──
        let idle_ok = now.duration_since(self.last_move) >= Duration::from_millis(700);
        let cast_gap_ok = now.duration_since(self.last_cast) >= Duration::from_millis(650);

        // ── Self heal (priest / kurian) ─────────────────────────────
        if idle_ok
            && cast_gap_ok
            && self.max_hp > 0
            && self.hp > 0
            && (self.hp as i32) * 100 / (self.max_hp as i32) < 60
        {
            if let Some(i) = self.heals.iter().position(|s| {
                now >= s.next_use && (!self.mp_known || self.mp as i32 >= s.mp as i32)
            }) {
                let (id, name, recast) = {
                    let s = &self.heals[i];
                    (s.id, s.name, s.recast)
                };
                send_magic(wr, aes, sequence, 1, id, self.my_sid, self.my_sid).await?;
                send_magic(wr, aes, sequence, 3, id, self.my_sid, self.my_sid).await?;
                self.heals[i].next_use = now + recast;
                self.last_cast = now;
                println!("[{my_label}] heal {name} hp={}/{}", self.hp, self.max_hp);
                return Ok(());
            }
        }

        // ── Enemy debuffs (priest healer): AC/HP shred on the focus target ──
        if mode == Mode::Attack
            && idle_ok
            && cast_gap_ok
            && !self.debuffs.is_empty()
            && dist <= 24.0
        {
            if let Some(i) = self.debuffs.iter().position(|s| {
                now >= s.next_use && (!self.mp_known || self.mp as i32 >= s.mp as i32)
            }) {
                let (id, name, recast) = {
                    let s = &self.debuffs[i];
                    (s.id, s.name, s.recast)
                };
                send_magic(wr, aes, sequence, 1, id, self.my_sid, tsid).await?;
                send_magic(wr, aes, sequence, 3, id, self.my_sid, tsid).await?;
                self.debuffs[i].next_use = now + recast;
                self.last_cast = now;
                println!("[{my_label}] debuff {name}({id}) -> {tsid} dist={dist:.1}");
                return Ok(());
            }
        }

        // ── Class skill rotation ────────────────────────────────────
        if mode == Mode::Attack && idle_ok && cast_gap_ok {
            if let Some(i) = self.skills.iter().position(|s| {
                now >= s.next_use
                    && (!self.mp_known || self.mp as i32 >= s.mp as i32)
                    && dist
                        <= if s.range > 0.0 {
                            s.range
                        } else {
                            ATTACK_DIST + 0.4
                        }
            }) {
                let (id, name, recast) = {
                    let s = &self.skills[i];
                    (s.id, s.name, s.recast)
                };
                send_magic(wr, aes, sequence, 1, id, self.my_sid, tsid).await?;
                send_magic(wr, aes, sequence, 3, id, self.my_sid, tsid).await?;
                self.skills[i].next_use = now + recast;
                self.last_cast = now;
                println!("[{my_label}] skill {name}({id}) -> {tsid} dist={dist:.1}");
                return Ok(());
            }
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

    async fn try_party_heal(
        &mut self,
        wr: &mut tokio::net::tcp::OwnedWriteHalf,
        aes: &AesCryption,
        sequence: &mut u8,
        my_label: &str,
        now: Instant,
    ) -> Result<bool> {
        if !self.auto_mode || self.heals.is_empty() || self.party.is_empty() {
            return Ok(false);
        }
        let idle_ok = now.duration_since(self.last_move) >= Duration::from_millis(700);
        let cast_gap_ok = now.duration_since(self.last_cast) >= Duration::from_millis(650);
        if !idle_ok || !cast_gap_ok {
            return Ok(false);
        }
        let mut worst: Option<(u32, i32)> = None;
        for (sid, m) in self.party.iter() {
            if m.max_hp <= 0 || m.hp <= 0 {
                continue;
            }
            let pct = m.hp as i32 * 100 / m.max_hp as i32;
            if pct >= self.heal_threshold {
                continue;
            }
            let Some(e) = self.entities.get(sid) else { continue };
            let d = ((e.x - self.my_x).powi(2) + (e.z - self.my_z).powi(2)).sqrt();
            if d > 24.0 {
                continue;
            }
            if worst.map(|(_, wp)| pct < wp).unwrap_or(true) {
                worst = Some((*sid, pct));
            }
        }
        let Some((sid, pct)) = worst else { return Ok(false) };
        let order: Vec<usize> = if pct < 35 {
            (0..self.heals.len()).rev().collect()
        } else {
            (0..self.heals.len()).collect()
        };
        let mut chosen = None;
        for i in order {
            let sl = &self.heals[i];
            if now >= sl.next_use && (!self.mp_known || self.mp as i32 >= sl.mp as i32) {
                chosen = Some(i);
                break;
            }
        }
        let Some(i) = chosen else { return Ok(false) };
        let (id, name, recast) = {
            let sl = &self.heals[i];
            (sl.id, sl.name, sl.recast)
        };
        send_magic(wr, aes, sequence, 1, id, self.my_sid, sid).await?;
        send_magic(wr, aes, sequence, 3, id, self.my_sid, sid).await?;
        self.heals[i].next_use = now + recast;
        self.last_cast = now;
        println!("[{my_label}] party heal {name} -> {sid} pct={pct}");
        Ok(true)
    }

    fn passable_here(&self, x: f32, z: f32) -> bool {
        if self.zone != 72 {
            return true;
        }
        match ardream_grid() {
            Some(g) => g.passable(x, z),
            None => true,
        }
    }

    fn line_clear(&self, ax: f32, az: f32, bx: f32, bz: f32) -> bool {
        if self.zone != 72 {
            return true;
        }
        let Some(g) = ardream_grid() else { return true };
        let d = ((bx - ax).powi(2) + (bz - az).powi(2)).sqrt();
        let steps = (d / 1.5).ceil().max(1.0) as usize;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            if !g.passable(ax + (bx - ax) * t, az + (bz - az) * t) {
                return false;
            }
        }
        true
    }

    /// Ardream roam (like real KO PvP videos): each 8-man party moves from one
    /// hunting spot to the next and stays as a tight formation — instead of all
    /// 300 bots converging on the map centre.
    fn advance_goal(&self) -> Option<(u32, f32, f32)> {
        if self.zone != 72 {
            return None;
        }
        // Verified passable spots on freezone_a (rolling hills, passes, crossroad).
        const POIS: [(f32, f32); 12] = [
            (522.0, 518.0),
            (522.0, 252.0),
            (522.0, 802.0),
            (802.0, 522.0),
            (232.0, 522.0),
            (332.0, 332.0),
            (702.0, 702.0),
            (702.0, 302.0),
            (352.0, 702.0),
            (652.0, 452.0),
            (432.0, 602.0),
            (602.0, 352.0),
        ];
        let key = if self.leader_name.is_empty() {
            &self.my_name
        } else {
            &self.leader_name
        };
        let pseed = key
            .bytes()
            .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        // Party holds a spot ~180 s, then rotates to the next one (same for all members).
        let idx = ((t / 180).wrapping_add(pseed)) as usize % POIS.len();
        let (px, pz) = POIS[idx];
        let is_leader =
            self.leader_name.is_empty() || self.my_name.eq_ignore_ascii_case(&self.leader_name);
        if is_leader {
            return Some((0, px, pz));
        }
        // Members sit in a tight ring around the party leader (priest/mages behind).
        let h = self
            .my_name
            .bytes()
            .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let ang = (h % 360) as f32 * std::f32::consts::PI / 180.0;
        let rad = 2.5 + ((h / 360) % 5) as f32;
        // Live leader position wins over the scheduled route point.
        let (bx, bz) = self
            .entities
            .values()
            .find(|e| e.name.eq_ignore_ascii_case(&self.leader_name))
            .map(|e| (e.x, e.z))
            .unwrap_or((px, pz));
        Some((0, bx + ang.cos() * rad, bz + ang.sin() * rad))
    }

    /// Priority target: enemy priest > mage > rogue > warrior (closest within tier).
    /// Holds the current target for 12 s so a party converges on one target.
    /// Leader position when visible (party fights/roams as one unit around it).
    fn party_anchor(&self) -> Option<(f32, f32)> {
        if self.leader_name.is_empty() {
            return None;
        }
        self.entities
            .values()
            .find(|e| e.name.eq_ignore_ascii_case(&self.leader_name))
            .map(|e| (e.x, e.z))
    }

    fn pick_enemy(&mut self, now: Instant) -> Option<(u32, f32, f32)> {
        let is_leader = self.leader_name.is_empty()
            || self.my_name.eq_ignore_ascii_case(&self.leader_name);
        // Party members only open fire when the enemy is close to the party leader,
        // so the group keeps roaming together instead of splitting into solo chases.
        let (ax, az, ar) = match self.party_anchor() {
            Some((lx, lz)) if !is_leader => (lx, lz, 30.0),
            _ => (self.my_x, self.my_z, 40.0),
        };
        if let Some((sid, at)) = self.hold {
            if at.elapsed() < Duration::from_secs(12) {
                if let Some(e) = self.entities.get(&sid) {
                    if e.nation != self.my_nation && is_roster_bot(&e.name) {
                        let da = ((e.x - ax).powi(2) + (e.z - az).powi(2)).sqrt();
                        let d = ((e.x - self.my_x).powi(2) + (e.z - self.my_z).powi(2)).sqrt();
                        if da <= 70.0 && d <= 90.0 {
                            return Some((sid, e.x, e.z));
                        }
                    }
                }
            }
        }
        let mut best: Option<(u32, f32, f32, f32)> = None;
        for (sid, e) in &self.entities {
            if e.nation == self.my_nation || e.name.is_empty() || !is_roster_bot(&e.name) {
                continue;
            }
            let da = ((e.x - ax).powi(2) + (e.z - az).powi(2)).sqrt();
            let d = ((e.x - self.my_x).powi(2) + (e.z - self.my_z).powi(2)).sqrt();
            if da > ar && d > 18.0 {
                continue;
            }
            let score = da + class_prio(e.class) * 18.0;
            if best.map(|(_, _, _, b)| score < b).unwrap_or(true) {
                best = Some((*sid, e.x, e.z, score));
            }
        }
        let out = best.map(|(s, x, z, _)| (s, x, z));
        if let Some((s, _, _)) = out {
            self.hold = Some((s, now));
        }
        out
    }

    fn find_target(&self) -> Option<(u32, f32, f32)> {
        let needle = self.target.to_lowercase();
        self.entities
            .iter()
            .find(|(_, e)| e.name.to_lowercase() == needle)
            .map(|(sid, e)| (*sid, e.x, e.z))
    }
}

async fn send_magic(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    aes: &AesCryption,
    sequence: &mut u8,
    sub_opcode: u8,
    skill_id: u32,
    caster: u32,
    target: u32,
) -> Result<()> {
    let mut p = Packet::new(Opcode::WizMagicProcess as u8);
    p.write_u8(sub_opcode);
    p.write_u32(skill_id);
    p.write_u32(caster);
    p.write_u32(target);
    for _ in 0..7 {
        p.write_u32(0);
    }
    send_game(wr, aes, sequence, &p).await?;
    Ok(())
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
    let class = r.read_u16()?;
    let x = r.read_u16()? as f32 / 10.0;
    let z = r.read_u16()? as f32 / 10.0;
    let _y = r.read_u16()?;
    Some(Entity {
        name,
        nation,
        class,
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
    let auto_mode = matches!(
        env::var("HYBRID_AUTO").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    );
    let roster = match env::var("HYBRID_ROSTER") {
        Ok(path) => load_roster(&path),
        Err(_) => HashMap::new(),
    };
    let _ = ROSTER_NAMES.set(roster.keys().map(|n| n.to_lowercase()).collect());

    println!(
        "hybrid_bot: {} bot(s) -> {} mode={:?} target={}",
        specs.len(),
        game_addr,
        mode,
        target
    );
    let mut handles = Vec::new();
    let stagger_ms: u64 = env::var("HYBRID_STAGGER_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    for (idx, spec) in specs.into_iter().enumerate() {
        if stagger_ms > 0 && idx > 0 {
            tokio::time::sleep(Duration::from_millis(stagger_ms)).await;
        }
        let addr = game_addr.clone();
        let target = target.clone();
        let mates = party_mates(&roster, &spec.character);
        let leader = party_leader(&roster, &spec.character);
        let prole = priest_role(&roster, &spec.character);
        handles.push(tokio::spawn(async move {
            loop {
                if let Err(e) = run_bot(&addr, &spec, &target, mode, auto_mode, mates.clone(), leader.clone(), prole).await {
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

#[derive(Clone, Debug, Default)]
struct RosterEntry {
    party: String,
    kind: String,
    role: String,
    leader: bool,
}

/// Load roster TSV: name  nation  class  party  kind  role
fn load_roster(path: &str) -> HashMap<String, RosterEntry> {
    let mut out = HashMap::new();
    let Ok(content) = std::fs::read_to_string(path) else {
        return out;
    };
    for line in content.lines().skip(1) {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() >= 7 {
            out.insert(
                f[0].to_string(),
                RosterEntry {
                    party: f[3].to_string(),
                    kind: f[4].to_string(),
                    role: f[5].to_string(),
                    leader: f[6].trim() == "1",
                },
            );
        }
    }
    out
}

fn party_mates(roster: &HashMap<String, RosterEntry>, name: &str) -> Vec<String> {
    let Some(me) = roster.get(name) else {
        return Vec::new();
    };
    if me.party.is_empty() || me.party == "-" {
        return Vec::new();
    }
    roster
        .iter()
        .filter(|(n, e)| e.party == me.party && !n.eq_ignore_ascii_case(name))
        .map(|(n, _)| n.clone())
        .collect()
}

/// 1 = buffer priest (buffs + res), 2 = healer/debuffer, 3 = lone priest, 0 = other.
fn priest_role(roster: &HashMap<String, RosterEntry>, name: &str) -> u8 {
    let Some(me) = roster.get(name) else { return 0 };
    if me.role != "P" {
        return 0;
    }
    if me.party.is_empty() || me.party == "-" {
        return 3;
    }
    let mut priests: Vec<&String> = roster
        .iter()
        .filter(|(_, e)| e.party == me.party && e.role == "P")
        .map(|(n, _)| n)
        .collect();
    priests.sort();
    if priests.len() <= 1 {
        return 3;
    }
    match priests.iter().position(|n| n.eq_ignore_ascii_case(name)) {
        Some(0) => 1,
        _ => 2,
    }
}

fn party_leader(roster: &HashMap<String, RosterEntry>, name: &str) -> String {
    let Some(me) = roster.get(name) else {
        return String::new();
    };
    if me.leader {
        return name.to_string();
    }
    if me.party.is_empty() || me.party == "-" {
        return String::new();
    }
    roster
        .iter()
        .find(|(_, e)| e.party == me.party && e.leader)
        .map(|(n, _)| n.clone())
        .unwrap_or_default()
}

async fn run_bot(
    addr: &str,
    spec: &Spec,
    target: &str,
    mode: Mode,
    auto_mode: bool,
    mates: Vec<String>,
    leader_name: String,
    priest_role: u8,
) -> Result<()> {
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
    let my_nation = if spec.class >= 200 { 2 } else { 1 };
    let mut bot = Bot::new(
        target.to_string(),
        mode,
        zone,
        0,
        0.0,
        0.0,
        spec.class,
        auto_mode,
        mates,
        leader_name,
        my_nation,
        priest_role,
    );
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
